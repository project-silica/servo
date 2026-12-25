/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::VecDeque;

use media_ring::BitstreamRing;

const BEHIND: u64 = 8 << 20;

#[derive(Default)]
pub(crate) struct Input {
    chunks: VecDeque<Vec<u8>>,
    start: u64,
    at: u64,
    end: u64,
    chunk: usize,
    within: usize,
    pub(crate) complete: bool,
}

impl Input {
    pub(crate) fn len(&self) -> u64 {
        self.end - self.start
    }

    pub(crate) fn range(&self) -> std::ops::Range<u64> {
        self.start..self.end
    }

    pub(crate) fn ahead(&self) -> u64 {
        self.end - self.at
    }

    pub(crate) fn read(&self, ring: &BitstreamRing) -> u64 {
        self.at.saturating_sub(ring.readable() as u64)
    }

    pub(crate) fn push(&mut self, data: Vec<u8>) {
        if !data.is_empty() {
            self.end += data.len() as u64;
            self.chunks.push_back(data);
        }
    }

    pub(crate) fn go_to(&mut self, offset: u64) -> bool {
        if !(self.start..=self.end).contains(&offset) {
            return false;
        }
        (self.at, self.chunk) = (offset, 0);
        let mut left = (offset - self.start) as usize;
        while let Some(chunk) = self.chunks.get(self.chunk) &&
            left >= chunk.len()
        {
            left -= chunk.len();
            self.chunk += 1;
        }
        self.within = left;
        true
    }

    pub(crate) fn restart(&mut self, offset: u64) {
        *self = Self {
            start: offset,
            at: offset,
            end: offset,
            ..Self::default()
        };
    }

    pub(crate) fn feed(&mut self, ring: &BitstreamRing) -> bool {
        let before = self.at;
        while let Some(chunk) = self.chunks.get(self.chunk) {
            let written = ring.write(&chunk[self.within..]);
            if written == 0 {
                break;
            }
            self.at += written as u64;
            self.within += written;
            if self.within == chunk.len() {
                (self.chunk, self.within) = (self.chunk + 1, 0);
            }
        }
        let ends = self.complete && self.at == self.end && !ring.is_eos();
        if ends {
            ring.set_eos(true);
        }
        self.at != before || ends
    }

    pub(crate) fn trim(&mut self, limit: u64) {
        while self.len() > limit &&
            let Some(first) = self.chunks.front() &&
            self.start + first.len() as u64 + BEHIND <= self.at
        {
            self.start += first.len() as u64;
            self.chunks.pop_front();
            self.chunk -= 1;
        }
    }
}
