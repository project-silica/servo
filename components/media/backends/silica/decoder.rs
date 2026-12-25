/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::{Arc, Mutex, OnceLock};
use std::{fs, io};

use log::warn;
use silica_native::{
    CapHandle, ChildProc, ChildSpecEx, ChildWatch, NativeChannel, NativeGrant, ObjectType,
    OwnedObject, PreparedImage, rights, sched_cap, sched_count, signal_notification,
};
use silica_protocols::media::session;

const IMAGE: &str = "/bundle/media-decoder.elf";

fn image() -> io::Result<&'static PreparedImage> {
    static PREPARED: OnceLock<PreparedImage> = OnceLock::new();
    if let Some(image) = PREPARED.get() {
        return Ok(image);
    }
    let image = PreparedImage::new(&fs::read(IMAGE)?).ok_or(io::ErrorKind::OutOfMemory)?;
    Ok(PREPARED.get_or_init(|| image))
}

pub(crate) struct Decoder {
    service: Arc<Mutex<Option<OwnedObject>>>,
    _child: ChildProc,
    _watch: ChildWatch,
}

impl Decoder {
    pub(crate) fn start(memory_bits: u8, wake: &OwnedObject) -> io::Result<Self> {
        let image = image()?;
        let service = OwnedObject::new(ObjectType::Endpoint, 0).ok_or(io::ErrorKind::OutOfMemory)?;
        let serves = service.slot();
        let service = Arc::new(Mutex::new(Some(service)));
        let wake = wake.derive(rights::WRITE, 1).ok_or(io::ErrorKind::OutOfMemory)?;
        let ends = service.clone();
        let watch = ChildWatch::new(move |end| {
            warn!("media-decoder ended: {end:?}");
            ends.lock().unwrap().take();
            signal_notification(wake.slot());
        })?;
        let sched_extra: Vec<u64> = (1..sched_count()).filter_map(sched_cap).collect();
        let child = ChildProc::spawn_ex(&ChildSpecEx {
            image: &[],
            prepared: Some(image),
            interp: &[],
            mem_bits: memory_bits,
            aspace_bits: 19,
            space_bits: 10,
            stack_bits: 18,
            isolated: false,
            id: 1,
            exit_ep: watch.endpoint(),
            fault_ep: watch.endpoint(),
            sched_cap: 0,
            sched_extra: &sched_extra,
            grants: &[NativeGrant::lend(serves, rights::CALL)],
            args: [0; 8],
            options: b"name=media-decoder",
        })?;
        Ok(Self {
            service,
            _child: child,
            _watch: watch,
        })
    }

    pub(crate) fn client(&self) -> Option<session::Client<NativeChannel, CapHandle>> {
        let service = self.service.lock().unwrap();
        let calls = service.as_ref()?.derive(rights::CALL, 0)?;
        Some(session::Client::from(NativeChannel::owned(calls)))
    }

    pub(crate) fn has_ended(&self) -> bool {
        self.service.lock().unwrap().is_none()
    }
}
