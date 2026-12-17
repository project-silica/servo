// Native Silica OS `ipc-channel` transport over kernel `Endpoint`s and shared `Frame`s.
//
// Zero `AF_UNIX`, zero `SCM_RIGHTS`, zero polling:
// - In-process channels use zero-syscall `crossbeam_channel` queues and promote
//   seamlessly to kernel `Endpoint`s when sent across a process boundary.
// - Cross-process channels (`OsIpcOneShotServer` + `ASPACE_ISOLATED` content
//   processes) transfer arbitrary payloads in kernel `Frame` capabilities
//   (`OwnedMem` -> `PeerMem`) and pass child channels as `Endpoint` capabilities.

use crate::ipc::IpcMessage;
use crossbeam_channel::{self, Receiver, RecvTimeoutError, Select, Sender, TryRecvError};
use silica_native::{
    rights, CapHandle, ObjectType, OwnedMem, OwnedObject, PeerMem, WaitMode,
    grant_slot, process_option, raw_recv_caps, raw_send_caps,
};
use std::cell::{Ref, RefCell};
use std::collections::HashMap;
use std::fmt::{self, Debug, Formatter};
use std::io;
use std::ops::{Deref, RangeFrom};
use std::slice;
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;
use std::time::Duration;
use thiserror::Error;
use uuid::Uuid;

const LABEL_HEADER: u64 = 0x5349_4C31;
const LABEL_CHANNEL: u64 = 0x5349_4C32;
const LABEL_SHM: u64 = 0x5349_4C33;
const LABEL_CLOSE: u64 = 0x5349_4C34;

const CHAN_KIND_SENDER: u64 = 0;
const CHAN_KIND_RECEIVER: u64 = 1;

#[derive(Debug, Error)]
pub enum OsTrySelectError {
    #[error("Error in IO: {0}.")]
    IoError(#[from] ChannelError),
    #[error("No messages were received and no disconnections occurred.")]
    Empty,
}

#[derive(Clone)]
struct ServerRecord {
    sender: OsIpcSender,
    conn_sender: Sender<bool>,
    conn_receiver: Receiver<bool>,
    endpoint_cap: Option<u64>,
}

impl ServerRecord {
    fn new(sender: OsIpcSender, endpoint_cap: Option<u64>) -> ServerRecord {
        let (tx, rx) = crossbeam_channel::unbounded::<bool>();
        ServerRecord {
            sender,
            conn_sender: tx,
            conn_receiver: rx,
            endpoint_cap,
        }
    }

    fn accept(&self) {
        let _ = self.conn_receiver.recv();
    }

    fn connect(&self) {
        let _ = self.conn_sender.send(true);
    }
}

static ONE_SHOT_SERVERS: LazyLock<Mutex<HashMap<String, ServerRecord>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Look up the kernel `Endpoint` capability slot for a live `OsIpcOneShotServer`
/// so `constellation/sandboxing.rs` can grant it to an `ASPACE_ISOLATED` child.
pub fn oneshot_server_endpoint(name: &str) -> Option<u64> {
    ONE_SHOT_SERVERS
        .lock()
        .ok()?
        .get(name)
        .and_then(|rec| rec.endpoint_cap)
}

/// Close the one-shot server that `sends` was derived from, for a process that
/// ended and so cannot: `accept` fails if it still waits.
pub fn close_oneshot_server(sends: &CapHandle) {
    let _ = raw_send_caps(sends.slot(), LABEL_CLOSE, &[], Vec::new());
}

struct ChannelMessage(IpcMessage);

fn frame_bits_for_len(len: usize) -> Option<u8> {
    if len == 0 {
        return None;
    }
    let pages = len.div_ceil(4096);
    let pow2_pages = pages.next_power_of_two();
    let bits = 12 + pow2_pages.trailing_zeros() as u8;
    if (12..=30).contains(&bits) {
        Some(bits)
    } else {
        None
    }
}

/// Spawn a kernel-endpoint receive pump draining cross-process messages into a
/// local `crossbeam_channel::Sender<ChannelMessage>`.
fn spawn_endpoint_pump(
    ep_slot: u64,
    _keep_alive: Option<Arc<EndpointOwner>>,
    tx: Sender<ChannelMessage>,
    on_first_msg: Option<Sender<bool>>,
) {
    let _ = thread::Builder::new()
        .name("silica-ipc-rx".into())
        .spawn(move || {
            let mut notified = false;
            loop {
                let Some(hdr) = raw_recv_caps(ep_slot, WaitMode::Forever) else {
                    break;
                };
                if hdr.label == LABEL_CLOSE {
                    break;
                }
                if hdr.label != LABEL_HEADER {
                    continue;
                }
                if !notified {
                    notified = true;
                    if let Some(ref ready) = on_first_msg {
                        let _ = ready.send(true);
                    }
                }
                let data_len = hdr.words[0] as usize;
                let num_channels = hdr.words[1] as usize;
                let num_shms = hdr.words[2] as usize;

                let data = if data_len == 0 {
                    Vec::new()
                } else if let Some(frame_cap) = hdr.caps.into_iter().next() {
                    if let Some(peer) = PeerMem::map(frame_cap, false) {
                        let copy_len = data_len.min(peer.len());
                        unsafe { slice::from_raw_parts(peer.as_ptr(), copy_len).to_vec() }
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                };

                let mut channels = Vec::with_capacity(num_channels);
                for _ in 0..num_channels {
                    let Some(cmsg) = raw_recv_caps(ep_slot, WaitMode::Forever) else {
                        return;
                    };
                    if cmsg.label != LABEL_CHANNEL {
                        continue;
                    }
                    let kind = cmsg.words[0];
                    if let Some(ep_cap) = cmsg.caps.into_iter().next() {
                        let owner = Arc::new(EndpointOwner::Derived(ep_cap));
                        let chan = if kind == CHAN_KIND_SENDER {
                            OsIpcChannel::Sender(OsIpcSender::from_endpoint(owner))
                        } else {
                            let (c_tx, c_rx) = crossbeam_channel::unbounded();
                            let slot = owner.slot();
                            spawn_endpoint_pump(slot, Some(owner), c_tx, None);
                            OsIpcChannel::Receiver(OsIpcReceiver::new(c_rx))
                        };
                        channels.push(OsOpaqueIpcChannel::new(chan));
                    }
                }

                let mut shms = Vec::with_capacity(num_shms);
                for _ in 0..num_shms {
                    let Some(smsg) = raw_recv_caps(ep_slot, WaitMode::Forever) else {
                        return;
                    };
                    if smsg.label != LABEL_SHM {
                        continue;
                    }
                    let shm_len = smsg.words[0] as usize;
                    if let Some(frame_cap) = smsg.caps.into_iter().next() {
                        if let Some(peer) = PeerMem::map(frame_cap, false) {
                            let clamped = shm_len.min(peer.len());
                            let peer_arc = Arc::new(peer);
                            shms.push(OsIpcSharedMemory {
                                ptr: peer_arc.as_ptr() as *mut u8,
                                length: clamped,
                                backing: ShmBacking::Peer(peer_arc),
                            });
                        }
                    }
                }

                let msg = IpcMessage::new(data, channels, shms);
                if tx.send(ChannelMessage(msg)).is_err() {
                    break;
                }
            }
            // Closed before anyone connected: whoever waits for the first
            // message finds the channel closed.
            if let (false, Some(ready)) = (notified, on_first_msg) {
                drop(tx);
                let _ = ready.send(true);
            }
            drop(_keep_alive);
        });
}

/// Bridge a local `OsIpcReceiver` onto a freshly created kernel `Endpoint` so a
/// remote process holding the derived `Endpoint` cap can send to it.
fn bridge_sender_to_endpoint(local_tx: Sender<ChannelMessage>) -> Option<CapHandle> {
    let ep_obj = OwnedObject::new(ObjectType::Endpoint, 0)?;
    let send_cap = CapHandle::derive(ep_obj.slot(), rights::ALL, 0)?;
    let owner = Arc::new(EndpointOwner::Owned(ep_obj));
    let slot = owner.slot();
    spawn_endpoint_pump(slot, Some(owner), local_tx, None);
    Some(send_cap)
}

/// Bridge a local `OsIpcReceiver` out to a remote process by forwarding all
/// messages arriving on `local_rx` across a newly allocated kernel `Endpoint`.
fn bridge_receiver_to_endpoint(local_rx: Receiver<ChannelMessage>) -> Option<CapHandle> {
    let ep_obj = OwnedObject::new(ObjectType::Endpoint, 0)?;
    let recv_cap = CapHandle::derive(ep_obj.slot(), rights::ALL, 0)?;
    let owner = Arc::new(EndpointOwner::Owned(ep_obj));
    let remote_tx = OsIpcSender::from_endpoint(owner);
    let _ = thread::Builder::new()
        .name("silica-ipc-tx".into())
        .spawn(move || {
            while let Ok(ChannelMessage(mut msg)) = local_rx.recv() {
                let ports: Vec<OsIpcChannel> = msg
                    .os_ipc_channels
                    .drain(..)
                    .filter_map(|opaque| opaque.channel.into_inner())
                    .collect();
                if remote_tx
                    .send(&msg.data, ports, msg.os_ipc_shared_memory_regions)
                    .is_err()
                {
                    break;
                }
            }
        });
    Some(recv_cap)
}

#[derive(Debug)]
enum EndpointOwner {
    Owned(OwnedObject),
    Derived(CapHandle),
    BorrowedSlot(u64),
}

impl EndpointOwner {
    fn slot(&self) -> u64 {
        match self {
            EndpointOwner::Owned(obj) => obj.slot(),
            EndpointOwner::Derived(cap) => cap.slot(),
            EndpointOwner::BorrowedSlot(slot) => *slot,
        }
    }
}

pub fn channel() -> Result<(OsIpcSender, OsIpcReceiver), ChannelError> {
    let (base_sender, base_receiver) = crossbeam_channel::unbounded::<ChannelMessage>();
    Ok((
        OsIpcSender::new_local(base_sender),
        OsIpcReceiver::new(base_receiver),
    ))
}

#[derive(Debug)]
pub struct OsIpcReceiver {
    receiver: RefCell<Option<Receiver<ChannelMessage>>>,
}

impl OsIpcReceiver {
    fn new(receiver: Receiver<ChannelMessage>) -> OsIpcReceiver {
        OsIpcReceiver {
            receiver: RefCell::new(Some(receiver)),
        }
    }

    pub fn consume(&self) -> OsIpcReceiver {
        OsIpcReceiver {
            receiver: RefCell::new(self.receiver.borrow_mut().take()),
        }
    }

    pub fn recv(&self) -> Result<IpcMessage, ChannelError> {
        let r = self.receiver.borrow();
        let r = r.as_ref().ok_or(ChannelError::ChannelClosedError)?;
        match r.recv() {
            Ok(ChannelMessage(ipc_message)) => Ok(ipc_message),
            Err(_) => Err(ChannelError::ChannelClosedError),
        }
    }

    pub fn try_recv(&self) -> Result<IpcMessage, ChannelError> {
        let r = self.receiver.borrow();
        let r = r.as_ref().ok_or(ChannelError::ChannelClosedError)?;
        match r.try_recv() {
            Ok(ChannelMessage(ipc_message)) => Ok(ipc_message),
            Err(TryRecvError::Empty) => Err(ChannelError::ChannelEmpty),
            Err(TryRecvError::Disconnected) => Err(ChannelError::ChannelClosedError),
        }
    }

    pub fn try_recv_timeout(&self, duration: Duration) -> Result<IpcMessage, ChannelError> {
        let r = self.receiver.borrow();
        let r = r.as_ref().ok_or(ChannelError::ChannelClosedError)?;
        match r.recv_timeout(duration) {
            Ok(ChannelMessage(ipc_message)) => Ok(ipc_message),
            Err(RecvTimeoutError::Timeout) => Err(ChannelError::ChannelEmpty),
            Err(RecvTimeoutError::Disconnected) => Err(ChannelError::ChannelClosedError),
        }
    }
}

#[derive(Clone, Debug)]
enum SenderBackend {
    Local(Sender<ChannelMessage>),
    Endpoint(Arc<EndpointOwner>),
}

#[derive(Clone, Debug)]
pub struct OsIpcSender {
    backend: SenderBackend,
}

impl OsIpcSender {
    fn new_local(sender: Sender<ChannelMessage>) -> OsIpcSender {
        OsIpcSender {
            backend: SenderBackend::Local(sender),
        }
    }

    fn from_endpoint(owner: Arc<EndpointOwner>) -> OsIpcSender {
        OsIpcSender {
            backend: SenderBackend::Endpoint(owner),
        }
    }

    pub fn connect(name: String) -> Result<OsIpcSender, ChannelError> {
        if let Some(record) = ONE_SHOT_SERVERS
            .lock()
            .unwrap()
            .get(&name)
            .cloned()
        {
            record.connect();
            return Ok(record.sender);
        }

        // Cross-process bootstrap path: `constellation/sandboxing.rs` passes
        // `ipc_token=<name>` in process options and lends the one-shot server
        // `Endpoint` capability in grant slot 0.
        if process_option("ipc_token").as_deref() == Some(name.as_str()) {
            let ep = grant_slot(0);
            if ep != 0 {
                return Ok(OsIpcSender::from_endpoint(Arc::new(
                    EndpointOwner::BorrowedSlot(ep),
                )));
            }
        }

        Err(ChannelError::ChannelClosedError)
    }

    pub fn get_max_fragment_size() -> usize {
        // Silica `OwnedMem` supports up to 2^30 bytes; keep single fragment <= 64 MiB.
        64 * 1024 * 1024
    }

    pub fn send(
        &self,
        data: &[u8],
        ports: Vec<OsIpcChannel>,
        shared_memory_regions: Vec<OsIpcSharedMemory>,
    ) -> Result<(), ChannelError> {
        match &self.backend {
            SenderBackend::Local(tx) => {
                let os_ipc_channels = ports.into_iter().map(OsOpaqueIpcChannel::new).collect();
                let ipc_message =
                    IpcMessage::new(data.to_vec(), os_ipc_channels, shared_memory_regions);
                tx.send(ChannelMessage(ipc_message))
                    .map_err(|_| ChannelError::BrokenPipeError)
            },
            SenderBackend::Endpoint(owner) => {
                let ep = owner.slot();
                let mut hdr_caps = Vec::new();
                let _payload_mem = if !data.is_empty() {
                    let bits = frame_bits_for_len(data.len()).ok_or(ChannelError::UnknownError)?;
                    let mem = OwnedMem::new(bits).ok_or(ChannelError::UnknownError)?;
                    unsafe {
                        std::ptr::copy_nonoverlapping(data.as_ptr(), mem.as_mut_ptr(), data.len());
                    }
                    let cap = mem.derive_frame(false).ok_or(ChannelError::UnknownError)?;
                    hdr_caps.push(cap);
                    Some(mem)
                } else {
                    None
                };

                let words = [
                    data.len() as u64,
                    ports.len() as u64,
                    shared_memory_regions.len() as u64,
                    0,
                ];
                if !raw_send_caps(ep, LABEL_HEADER, &words, hdr_caps) {
                    return Err(ChannelError::BrokenPipeError);
                }

                for port in ports {
                    let (kind, cap) = match port {
                        OsIpcChannel::Sender(s) => {
                            let c = match s.backend {
                                SenderBackend::Endpoint(o) => {
                                    CapHandle::derive(o.slot(), rights::ALL, 0)
                                        .ok_or(ChannelError::UnknownError)?
                                },
                                SenderBackend::Local(ltx) => bridge_sender_to_endpoint(ltx)
                                    .ok_or(ChannelError::UnknownError)?,
                            };
                            (CHAN_KIND_SENDER, c)
                        },
                        OsIpcChannel::Receiver(r) => {
                            let lrx = r
                                .receiver
                                .into_inner()
                                .ok_or(ChannelError::ChannelClosedError)?;
                            let c = bridge_receiver_to_endpoint(lrx)
                                .ok_or(ChannelError::UnknownError)?;
                            (CHAN_KIND_RECEIVER, c)
                        },
                    };
                    if !raw_send_caps(ep, LABEL_CHANNEL, &[kind, 0, 0, 0], vec![cap]) {
                        return Err(ChannelError::BrokenPipeError);
                    }
                }

                for shm in shared_memory_regions {
                    let (cap, _keep) = shm.export_frame_cap().ok_or(ChannelError::UnknownError)?;
                    if !raw_send_caps(ep, LABEL_SHM, &[shm.length as u64, 0, 0, 0], vec![cap]) {
                        return Err(ChannelError::BrokenPipeError);
                    }
                }

                Ok(())
            },
        }
    }
}

pub struct OsIpcReceiverSet {
    incrementor: RangeFrom<u64>,
    receiver_ids: Vec<u64>,
    receivers: Vec<OsIpcReceiver>,
}

impl OsIpcReceiverSet {
    pub fn new() -> Result<OsIpcReceiverSet, ChannelError> {
        Ok(OsIpcReceiverSet {
            incrementor: 0..,
            receiver_ids: vec![],
            receivers: vec![],
        })
    }

    pub fn add(&mut self, receiver: OsIpcReceiver) -> Result<u64, ChannelError> {
        let last_index = self.incrementor.next().unwrap();
        self.receiver_ids.push(last_index);
        self.receivers.push(receiver.consume());
        Ok(last_index)
    }

    pub fn select(&mut self) -> Result<Vec<OsIpcSelectionResult>, ChannelError> {
        if self.receivers.is_empty() {
            return Err(ChannelError::UnknownError);
        }

        struct Remove(usize, u64);

        let Remove(r_index, r_id) = {
            let borrows: Vec<_> = self
                .receivers
                .iter()
                .map(|r| Ref::map(r.receiver.borrow(), |o| o.as_ref().unwrap()))
                .collect();

            let mut select = Select::new();
            for r in &borrows {
                select.recv(r);
            }
            let res = select.select();
            let receiver_index = res.index();
            let receiver_id = self.receiver_ids[receiver_index];
            if let Ok(ChannelMessage(ipc_message)) = res.recv(&borrows[receiver_index]) {
                return Ok(vec![OsIpcSelectionResult::DataReceived(
                    receiver_id,
                    ipc_message,
                )]);
            } else {
                Remove(receiver_index, receiver_id)
            }
        };
        self.receivers.remove(r_index);
        self.receiver_ids.remove(r_index);
        Ok(vec![OsIpcSelectionResult::ChannelClosed(r_id)])
    }

    pub fn try_select(&mut self) -> Result<Vec<OsIpcSelectionResult>, OsTrySelectError> {
        if self.receivers.is_empty() {
            return Err(OsTrySelectError::Empty);
        }

        struct Remove(usize, u64);

        let Remove(r_index, r_id) = {
            let borrows: Vec<_> = self
                .receivers
                .iter()
                .map(|r| Ref::map(r.receiver.borrow(), |o| o.as_ref().unwrap()))
                .collect();

            let mut select = Select::new();
            for r in &borrows {
                select.recv(r);
            }
            let Ok(res) = select.try_select() else {
                return Err(OsTrySelectError::Empty);
            };
            let receiver_index = res.index();
            let receiver_id = self.receiver_ids[receiver_index];
            if let Ok(ChannelMessage(ipc_message)) = res.recv(&borrows[receiver_index]) {
                return Ok(vec![OsIpcSelectionResult::DataReceived(
                    receiver_id,
                    ipc_message,
                )]);
            } else {
                Remove(receiver_index, receiver_id)
            }
        };
        self.receivers.remove(r_index);
        self.receiver_ids.remove(r_index);
        Ok(vec![OsIpcSelectionResult::ChannelClosed(r_id)])
    }

    pub fn try_select_timeout(
        &mut self,
        duration: Duration,
    ) -> Result<Vec<OsIpcSelectionResult>, OsTrySelectError> {
        if self.receivers.is_empty() {
            thread::sleep(duration);
            return Err(OsTrySelectError::Empty);
        }

        struct Remove(usize, u64);

        let Remove(r_index, r_id) = {
            let borrows: Vec<_> = self
                .receivers
                .iter()
                .map(|r| Ref::map(r.receiver.borrow(), |o| o.as_ref().unwrap()))
                .collect();

            let mut select = Select::new();
            for r in &borrows {
                select.recv(r);
            }
            let Ok(res) = select.select_timeout(duration) else {
                return Err(OsTrySelectError::Empty);
            };
            let receiver_index = res.index();
            let receiver_id = self.receiver_ids[receiver_index];
            if let Ok(ChannelMessage(ipc_message)) = res.recv(&borrows[receiver_index]) {
                return Ok(vec![OsIpcSelectionResult::DataReceived(
                    receiver_id,
                    ipc_message,
                )]);
            } else {
                Remove(receiver_index, receiver_id)
            }
        };
        self.receivers.remove(r_index);
        self.receiver_ids.remove(r_index);
        Ok(vec![OsIpcSelectionResult::ChannelClosed(r_id)])
    }
}

pub enum OsIpcSelectionResult {
    DataReceived(u64, IpcMessage),
    ChannelClosed(u64),
}

impl OsIpcSelectionResult {
    pub fn unwrap(self) -> (u64, IpcMessage) {
        match self {
            OsIpcSelectionResult::DataReceived(id, ipc_message) => (id, ipc_message),
            OsIpcSelectionResult::ChannelClosed(id) => {
                panic!("OsIpcSelectionResult::unwrap(): receiver ID {id} was closed!")
            },
        }
    }
}

pub struct OsIpcOneShotServer {
    receiver: OsIpcReceiver,
    name: String,
    _ep_owner: Option<Arc<EndpointOwner>>,
}

impl OsIpcOneShotServer {
    pub fn new() -> Result<(OsIpcOneShotServer, String), ChannelError> {
        let (local_tx, local_rx) = crossbeam_channel::unbounded::<ChannelMessage>();
        let sender = OsIpcSender::new_local(local_tx.clone());
        let receiver = OsIpcReceiver::new(local_rx);
        let name = Uuid::new_v4().to_string();

        // Also allocate a real Silica kernel `Endpoint` so a spawned
        // `ASPACE_ISOLATED` content process can connect with zero `AF_UNIX`.
        let (ep_owner, ep_slot) = match OwnedObject::new(ObjectType::Endpoint, 0) {
            Some(obj) => {
                let slot = obj.slot();
                (Some(Arc::new(EndpointOwner::Owned(obj))), Some(slot))
            },
            None => (None, None),
        };

        let record = ServerRecord::new(sender, ep_slot);
        let conn_notify = record.conn_sender.clone();
        ONE_SHOT_SERVERS
            .lock()
            .unwrap()
            .insert(name.clone(), record);

        if let Some(ref owner) = ep_owner {
            spawn_endpoint_pump(owner.slot(), Some(owner.clone()), local_tx, Some(conn_notify));
        }

        Ok((
            OsIpcOneShotServer {
                receiver,
                name: name.clone(),
                _ep_owner: ep_owner,
            },
            name,
        ))
    }

    pub fn accept(self) -> Result<(OsIpcReceiver, IpcMessage), ChannelError> {
        let record = ONE_SHOT_SERVERS
            .lock()
            .unwrap()
            .get(&self.name)
            .cloned()
            .ok_or(ChannelError::ChannelClosedError)?;
        record.accept();
        ONE_SHOT_SERVERS.lock().unwrap().remove(&self.name);
        // It holds a sender, which would keep a closed channel open.
        drop(record);
        let ipc_message = self.receiver.recv()?;
        Ok((self.receiver, ipc_message))
    }
}

#[derive(Debug)]
pub enum OsIpcChannel {
    Sender(OsIpcSender),
    Receiver(OsIpcReceiver),
}

#[derive(Debug)]
pub struct OsOpaqueIpcChannel {
    channel: RefCell<Option<OsIpcChannel>>,
}

impl OsOpaqueIpcChannel {
    fn new(channel: OsIpcChannel) -> OsOpaqueIpcChannel {
        OsOpaqueIpcChannel {
            channel: RefCell::new(Some(channel)),
        }
    }

    pub fn to_receiver(&self) -> OsIpcReceiver {
        match self.channel.borrow_mut().take().unwrap() {
            OsIpcChannel::Sender(_) => panic!("Opaque channel is not a receiver!"),
            OsIpcChannel::Receiver(r) => r,
        }
    }

    pub fn to_sender(&mut self) -> OsIpcSender {
        match self.channel.borrow_mut().take().unwrap() {
            OsIpcChannel::Sender(s) => s,
            OsIpcChannel::Receiver(_) => panic!("Opaque channel is not a sender!"),
        }
    }
}

#[derive(Clone)]
enum ShmBacking {
    Owned(Arc<OwnedMem>),
    Peer(Arc<PeerMem>),
    Heap(Arc<Vec<u8>>),
}

pub struct OsIpcSharedMemory {
    ptr: *mut u8,
    length: usize,
    backing: ShmBacking,
}

unsafe impl Send for OsIpcSharedMemory {}
unsafe impl Sync for OsIpcSharedMemory {}

impl Clone for OsIpcSharedMemory {
    fn clone(&self) -> OsIpcSharedMemory {
        OsIpcSharedMemory {
            ptr: self.ptr,
            length: self.length,
            backing: self.backing.clone(),
        }
    }
}

impl PartialEq for OsIpcSharedMemory {
    fn eq(&self, other: &OsIpcSharedMemory) -> bool {
        **self == **other
    }
}

impl Debug for OsIpcSharedMemory {
    fn fmt(&self, formatter: &mut Formatter) -> Result<(), fmt::Error> {
        (**self).fmt(formatter)
    }
}

impl Deref for OsIpcSharedMemory {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        if self.length == 0 {
            return &[];
        }
        if self.ptr.is_null() {
            panic!("attempted to access a consumed `OsIpcSharedMemory`")
        }
        unsafe { slice::from_raw_parts(self.ptr, self.length) }
    }
}

impl OsIpcSharedMemory {
    #[inline]
    pub unsafe fn deref_mut(&mut self) -> &mut [u8] {
        if self.length == 0 {
            return &mut [];
        }
        if self.ptr.is_null() {
            panic!("attempted to access a consumed `OsIpcSharedMemory`")
        }
        unsafe { slice::from_raw_parts_mut(self.ptr, self.length) }
    }

    pub fn take(self) -> Option<Vec<u8>> {
        match self.backing {
            ShmBacking::Heap(v) => Arc::into_inner(v),
            _ => Some(self.to_vec()),
        }
    }

    fn export_frame_cap(&self) -> Option<(CapHandle, Option<OwnedMem>)> {
        match &self.backing {
            ShmBacking::Owned(mem) => Some((mem.derive_frame(false)?, None)),
            ShmBacking::Peer(_) | ShmBacking::Heap(_) => {
                let bits = frame_bits_for_len(self.length.max(1))?;
                let mem = OwnedMem::new(bits)?;
                if self.length > 0 {
                    unsafe {
                        std::ptr::copy_nonoverlapping(self.ptr, mem.as_mut_ptr(), self.length);
                    }
                }
                let cap = mem.derive_frame(false)?;
                Some((cap, Some(mem)))
            },
        }
    }

    pub fn from_byte(byte: u8, length: usize) -> OsIpcSharedMemory {
        if length >= 4096 {
            if let Some(bits) = frame_bits_for_len(length) {
                if let Some(mem) = OwnedMem::new(bits) {
                    unsafe {
                        std::ptr::write_bytes(mem.as_mut_ptr(), byte, length);
                    }
                    let ptr = mem.as_mut_ptr();
                    return OsIpcSharedMemory {
                        ptr,
                        length,
                        backing: ShmBacking::Owned(Arc::new(mem)),
                    };
                }
            }
        }
        let mut v = Arc::new(vec![byte; length]);
        OsIpcSharedMemory {
            ptr: Arc::get_mut(&mut v).unwrap().as_mut_ptr(),
            length,
            backing: ShmBacking::Heap(v),
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> OsIpcSharedMemory {
        let length = bytes.len();
        if length >= 4096 {
            if let Some(bits) = frame_bits_for_len(length) {
                if let Some(mem) = OwnedMem::new(bits) {
                    unsafe {
                        std::ptr::copy_nonoverlapping(bytes.as_ptr(), mem.as_mut_ptr(), length);
                    }
                    let ptr = mem.as_mut_ptr();
                    return OsIpcSharedMemory {
                        ptr,
                        length,
                        backing: ShmBacking::Owned(Arc::new(mem)),
                    };
                }
            }
        }
        let mut v = Arc::new(bytes.to_vec());
        OsIpcSharedMemory {
            ptr: Arc::get_mut(&mut v).unwrap().as_mut_ptr(),
            length,
            backing: ShmBacking::Heap(v),
        }
    }
}

#[derive(Debug, PartialEq, Error)]
pub enum ChannelError {
    #[error("Channel Closed.")]
    ChannelClosedError,
    #[error("Broken Pipe.")]
    BrokenPipeError,
    #[error("Channel Empty.")]
    ChannelEmpty,
    #[error("Unknown Error.")]
    UnknownError,
}

impl ChannelError {
    #[allow(dead_code)]
    pub fn channel_is_closed(&self) -> bool {
        *self == ChannelError::ChannelClosedError
    }
}

impl From<ChannelError> for crate::IpcError {
    fn from(error: ChannelError) -> Self {
        match error {
            ChannelError::ChannelClosedError => crate::IpcError::Disconnected,
            e => crate::IpcError::Io(io::Error::from(e)),
        }
    }
}

impl From<ChannelError> for crate::TryRecvError {
    fn from(error: ChannelError) -> Self {
        match error {
            ChannelError::ChannelClosedError => {
                crate::TryRecvError::IpcError(crate::IpcError::Disconnected)
            },
            ChannelError::ChannelEmpty => crate::TryRecvError::Empty,
            e => crate::TryRecvError::IpcError(crate::IpcError::Io(io::Error::from(e))),
        }
    }
}

impl From<ChannelError> for io::Error {
    fn from(err: ChannelError) -> io::Error {
        match err {
            ChannelError::ChannelClosedError => {
                io::Error::new(io::ErrorKind::ConnectionReset, "silica ipc channel closed")
            },
            ChannelError::ChannelEmpty => {
                io::Error::new(io::ErrorKind::WouldBlock, "silica ipc channel empty")
            },
            ChannelError::BrokenPipeError => {
                io::Error::new(io::ErrorKind::BrokenPipe, "silica ipc peer closed")
            },
            ChannelError::UnknownError => io::Error::other("silica ipc error"),
        }
    }
}
