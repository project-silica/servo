/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use silica_audio::{HEADER_BYTES, OFF_CAPACITY, OFF_READ_POS, OFF_WAKE_FLAGS, OFF_WRITE_POS};
use silica_native::{
    CapHandle, NativeChannel, OwnedMem, OwnedObject, grant_slot, rights, signal_notification,
};
use silica_pkg::app::SLOT_AUDIO;
use silica_protocols::audio::mixer::{self, SampleFormat};

const CHANNELS: usize = 2;

pub(crate) struct Playback {
    client: mixer::Client<NativeChannel, CapHandle>,
    stream_id: u32,
    ring: OwnedMem,
    capacity: u32,
    period: u32,
    wake: CapHandle,
}

impl Playback {
    pub(crate) fn open(
        label: &str,
        sample_rate_hz: u32,
        ring_bits: u8,
        events: &OwnedObject,
    ) -> Option<Self> {
        let service = grant_slot(SLOT_AUDIO as u64);
        if service == 0 {
            return None;
        }
        let ring = OwnedMem::new(ring_bits)?;
        let capacity = ((ring.len() - HEADER_BYTES) / (CHANNELS * 4)) as u32;
        let mut client = mixer::Client::from(NativeChannel::new(service));
        ring.region().store_release32(OFF_CAPACITY, capacity);
        let opened = client
            .open_playback_v2(
                label,
                sample_rate_hz,
                CHANNELS as u32,
                SampleFormat::F32le,
                ring.derive_frame(true)?,
                events.derive(rights::WRITE, 1)?,
            )
            .ok()?;
        let period = u64::from(opened.period_frames) * u64::from(sample_rate_hz) /
            u64::from(opened.hw_sample_rate_hz.max(1));
        Some(Self {
            client,
            stream_id: opened.stream_id,
            ring,
            capacity,
            period: (period as u32).clamp(1, capacity / 4),
            wake: opened.wake,
        })
    }

    fn load(&self, offset: usize) -> u32 {
        self.ring.region().load_acquire32(offset)
    }

    fn store(&self, offset: usize, value: u32) {
        self.ring.region().store_release32(offset, value);
    }

    pub(crate) fn set_signals(&self, on: bool) {
        self.store(OFF_WAKE_FLAGS, u32::from(on));
    }

    pub(crate) fn period_frames(&self) -> u32 {
        self.period
    }

    pub(crate) fn queued_frames(&self) -> u32 {
        let queued = self.load(OFF_WRITE_POS).wrapping_sub(self.load(OFF_READ_POS));
        if queued > self.capacity { 0 } else { queued }
    }

    pub(crate) fn write(&self, samples: &[f32]) -> usize {
        let taken = self.load(OFF_READ_POS);
        let mut written = self.load(OFF_WRITE_POS);
        if written.wrapping_sub(taken) > self.capacity {
            written = taken;
        }
        let room = self.capacity - written.wrapping_sub(taken);
        let frames = (samples.len() / CHANNELS).min(room as usize);
        if frames == 0 {
            return 0;
        }
        let region = self.ring.region();
        for (i, frame) in samples.chunks_exact(CHANNELS).take(frames).enumerate() {
            let slot = (written.wrapping_add(i as u32) % self.capacity) as usize;
            for (channel, sample) in frame.iter().enumerate() {
                let offset = HEADER_BYTES + (slot * CHANNELS + channel) * 4;
                region.write32(offset, sample.clamp(-1., 1.).to_bits());
            }
        }
        self.store(OFF_WRITE_POS, written.wrapping_add(frames as u32));
        signal_notification(self.wake.slot());
        frames
    }

    pub(crate) fn take_back(&self) -> u32 {
        let queued = self.queued_frames();
        let back = queued.saturating_sub(self.period * 2);
        self.store(OFF_WRITE_POS, self.load(OFF_WRITE_POS).wrapping_sub(back));
        back
    }

    pub(crate) fn latency_frames(&mut self) -> Option<u32> {
        let reply = self.client.stream_clock(self.stream_id).ok()?;
        Some(reply.clock.latency_frames)
    }

    pub(crate) fn set_volume(&mut self, volume: f64, muted: bool) {
        let percent = (volume.clamp(0., 1.) * 100.).round() as u32;
        let _ = self
            .client
            .set_stream_volume(self.stream_id, percent, muted);
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        let _ = self.client.close_stream(self.stream_id);
    }
}
