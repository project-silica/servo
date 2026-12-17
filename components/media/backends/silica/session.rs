/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! What a decoder process works on, and the memory lent to it for that: the
//! input it reads, and the frames and samples it gives out.

use std::io;

use media_ring::{AudioRing, BitstreamRing, MAX_VIDEO_HEIGHT, MAX_VIDEO_WIDTH, PixelFmt, VideoPool};
use silica_native::{CapHandle, NativeChannel, OwnedMem, OwnedObject, rights};
use silica_protocols::media::session::{self, Container, PixelFormat, Status};

use crate::decoder::Decoder;

/// 512 KiB of input.
const INPUT_BITS: u8 = 19;
/// 256 KiB, 1.3 s of sound.
const AUDIO_BITS: u8 = 18;
/// Frames go elsewhere once their size is known.
const NO_FRAMES_BITS: u8 = 14;

pub(crate) struct DecodeSession {
    client: session::Client<NativeChannel, CapHandle>,
    decoder: Decoder,
    pub(crate) input: BitstreamRing,
    pub(crate) frames: VideoPool,
    pub(crate) audio: AudioRing,
    // The rings above are in these.
    _input_mem: OwnedMem,
    frames_mem: OwnedMem,
    _audio_mem: OwnedMem,
}

/// The decoder ended, or did not do as asked.
#[derive(Debug)]
pub(crate) struct Failed;

impl DecodeSession {
    /// Start a decoder with `2^memory_bits` bytes on an input of `len` bytes,
    /// if that is known. `wake` is signalled when there is something to do.
    pub(crate) fn start(
        memory_bits: u8,
        len: Option<u64>,
        wake: &OwnedObject,
    ) -> io::Result<Self> {
        let decoder = Decoder::start(memory_bits, wake)?;
        let memory = |bits| OwnedMem::new(bits).ok_or(io::ErrorKind::OutOfMemory);
        let (input_mem, frames_mem, audio_mem) =
            (memory(INPUT_BITS)?, memory(NO_FRAMES_BITS)?, memory(AUDIO_BITS)?);
        // SAFETY: each is new, for the whole length of its memory, and goes
        // before that does.
        let (input, frames, audio) = unsafe {
            (
                BitstreamRing::init(input_mem.as_mut_ptr(), input_mem.len()),
                VideoPool::init(
                    frames_mem.as_mut_ptr(),
                    frames_mem.len(),
                    PixelFmt::Bgra8888,
                ),
                AudioRing::init(audio_mem.as_mut_ptr(), audio_mem.len()),
            )
        };
        let (Some(input), Some(frames), Some(audio)) = (input, frames, audio) else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        input.set_input_len(len);

        let lend = |mem: &OwnedMem| mem.derive_frame(true).ok_or(io::ErrorKind::OutOfMemory);
        let mut client = decoder.client().ok_or(io::ErrorKind::BrokenPipe)?;
        client
            .open(
                Container::Auto,
                PixelFormat::Bgra8888,
                MAX_VIDEO_WIDTH,
                MAX_VIDEO_HEIGHT,
                lend(&input_mem)?,
                lend(&frames_mem)?,
                lend(&audio_mem)?,
                wake.derive(rights::WRITE, 1)
                    .ok_or(io::ErrorKind::OutOfMemory)?,
            )
            .map_err(|error| io::Error::other(format!("{error:?}")))?;
        client
            .set_playing(true)
            .map_err(|error| io::Error::other(format!("{error:?}")))?;
        Ok(Self {
            client,
            decoder,
            input,
            frames,
            audio,
            _input_mem: input_mem,
            frames_mem,
            _audio_mem: audio_mem,
        })
    }

    pub(crate) fn has_ended(&self) -> bool {
        self.decoder.has_ended()
    }

    /// Tell the decoder that input was written or output taken.
    pub(crate) fn moved(&mut self) -> Result<(), Failed> {
        self.client
            .push_data(0, false)
            .map(drop)
            .map_err(|_| Failed)
    }

    pub(crate) fn status(&mut self) -> Result<Status, Failed> {
        self.client
            .poll_status()
            .map(|reply| reply.status)
            .map_err(|_| Failed)
    }

    /// Go on from `target_us`; output from before is gone.
    pub(crate) fn seek(&mut self, target_us: u64) -> Result<(), Failed> {
        self.client.seek(target_us).map(drop).map_err(|_| Failed)
    }

    /// Have room for frames of this size.
    pub(crate) fn fit_frames(&mut self, width: u32, height: u32) -> Result<(), Failed> {
        let bytes = PixelFmt::Bgra8888.frame_bytes(width, height).ok_or(Failed)?;
        if bytes <= self.frames.max_payload_bytes() {
            return Ok(());
        }
        let bits =
            VideoPool::required_frame_bits(PixelFmt::Bgra8888, width, height).ok_or(Failed)?;
        let memory = OwnedMem::new(bits).ok_or(Failed)?;
        // SAFETY: the memory is new, and goes after the pool in it.
        let frames =
            unsafe { VideoPool::init(memory.as_mut_ptr(), memory.len(), PixelFmt::Bgra8888) }
                .ok_or(Failed)?;
        self.client
            .reconfigure_video(
                PixelFormat::Bgra8888,
                MAX_VIDEO_WIDTH,
                MAX_VIDEO_HEIGHT,
                memory.derive_frame(true).ok_or(Failed)?,
            )
            .map_err(|_| Failed)?;
        self.frames = frames;
        self.frames_mem = memory;
        Ok(())
    }
}
