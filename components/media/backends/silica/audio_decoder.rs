/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! `decodeAudioData`: a whole file is decoded in a decoder process.

use media_ring::{AudioResampler, OUTPUT_SAMPLE_RATE_HZ};
use servo_media_audio::decoder::{
    AudioDecoder, AudioDecoderCallbacks, AudioDecoderError, AudioDecoderOptions,
};
use silica_native::{ObjectType, OwnedObject, WaitMode, wait_notification};
use silica_protocols::media::session::AudioCodec;

use crate::session::{DecodeSession, Failed};

const DECODER_BITS: u8 = 26;

pub struct SilicaAudioDecoder;

impl AudioDecoder for SilicaAudioDecoder {
    fn decode(
        &self,
        data: Vec<u8>,
        callbacks: AudioDecoderCallbacks,
        options: Option<AudioDecoderOptions>,
    ) {
        let rate = options.unwrap_or_default().sample_rate as u32;
        match decode(&data, rate) {
            Ok(channels) => {
                callbacks.ready(channels.len() as u32);
                for (i, channel) in channels.into_iter().enumerate() {
                    // Channels are told as bits.
                    callbacks.progress(Box::new(channel), 1 << i);
                }
                callbacks.eos();
            },
            Err(error) => callbacks.error(error),
        }
    }
}

impl From<Failed> for AudioDecoderError {
    fn from(_: Failed) -> Self {
        Self::Backend("The media decoder failed".into())
    }
}

/// The sound in `data`, a vector for each channel, at `rate`.
fn decode(data: &[u8], rate: u32) -> Result<Vec<Vec<f32>>, AudioDecoderError> {
    let backend = |error: std::io::Error| AudioDecoderError::Backend(error.to_string());
    let wake = OwnedObject::new(ObjectType::Notification, 0)
        .ok_or_else(|| backend(std::io::ErrorKind::OutOfMemory.into()))?;
    let mut session =
        DecodeSession::start(DECODER_BITS, Some(data.len() as u64), &wake).map_err(backend)?;
    let mut at = 0;
    let mut pcm = vec![0; 8192];
    let mut resampler = AudioResampler::to_rate(OUTPUT_SAMPLE_RATE_HZ, rate);
    let mut resampled = Vec::new();
    let mut sides = [Vec::new(), Vec::new()];
    let channels = loop {
        if let Some((request, offset)) = session.input.asked() {
            at = data.len().min(offset as usize);
            session.input.restart(request);
        }
        let written = session.input.write(&data[at..]);
        at += written;
        let ends = at == data.len() && !session.input.is_eos();
        if ends {
            session.input.set_eos(true);
        }
        // Asked for first: all there was by then is read below.
        let status = session.status()?;
        let mut read = false;
        loop {
            let frames = session.audio.read_stereo_i16(&mut pcm);
            if frames == 0 {
                break;
            }
            read = true;
            let samples: Vec<f32> = pcm[..frames * 2]
                .iter()
                .map(|&sample| f32::from(sample) / 32768.)
                .collect();
            resampler.process(&samples, OUTPUT_SAMPLE_RATE_HZ, 2, &mut resampled);
            for frame in resampled.chunks_exact(2) {
                for (side, &sample) in sides.iter_mut().zip(frame) {
                    side.push(f32::from(sample) / 32768.);
                }
            }
        }
        // Pictures are of no interest, but the decoder has to get rid of them.
        let mut pixels = Vec::new();
        if status.info.width > 0 && session.frames.next_pts_us().is_none() {
            session.fit_frames(status.info.width, status.info.height)?;
        }
        while session.frames.next_pts_us().is_some() {
            session.frames.take_next(&mut pixels);
            read = true;
        }
        if status.eos {
            if status.info.audio_codec == AudioCodec::None || sides[0].is_empty() {
                return Err(AudioDecoderError::InvalidMediaFormat);
            }
            break status.info.audio_channels;
        }
        if written > 0 || ends || read {
            session.moved()?;
        }
        wait_notification(wake.slot(), WaitMode::Forever);
        if session.has_ended() {
            return Err(Failed.into());
        }
    };
    let mut sides: Vec<_> = sides.into();
    // One channel comes as two that are the same.
    sides.truncate((channels as usize).max(1));
    Ok(sides)
}
