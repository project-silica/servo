/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ffi::OsStr;
use std::{env, process};

#[cfg(any(
    target_os = "macos",
    all(
        not(target_os = "windows"),
        not(target_os = "ios"),
        not(target_os = "android"),
        not(target_env = "ohos"),
        not(target_os = "silica"),
        not(target_arch = "arm"),
        not(target_arch = "aarch64"),
        not(target_arch = "riscv32"),
        not(target_arch = "riscv64")
    )
))]
use gaol::profile::{Operation, PathPattern, Profile};
use serde::{Deserialize, Serialize};
use servo_config::opts::Opts;
use servo_config::prefs::Preferences;

use crate::event_loop::NewScriptEventLoopProcessInfo;
use crate::serviceworker::ServiceWorkerUnprivilegedContent;
use crate::sharedworker::SharedWorkerUnprivilegedContent;

#[derive(Deserialize, Serialize)]
#[expect(clippy::large_enum_variant)]
pub enum UnprivilegedContent {
    ScriptEventLoop(NewScriptEventLoopProcessInfo),
    ServiceWorker(ServiceWorkerUnprivilegedContent),
    SharedWorker(SharedWorkerUnprivilegedContent),
}

impl UnprivilegedContent {
    pub fn opts(&self) -> Opts {
        match self {
            UnprivilegedContent::ScriptEventLoop(content) => content.opts.clone(),
            UnprivilegedContent::ServiceWorker(content) => content.opts.clone(),
            UnprivilegedContent::SharedWorker(content) => content.opts.clone(),
        }
    }

    pub fn prefs(&self) -> &Preferences {
        match self {
            UnprivilegedContent::ScriptEventLoop(content) => &content.prefs,
            UnprivilegedContent::ServiceWorker(content) => &content.prefs,
            UnprivilegedContent::SharedWorker(content) => &content.prefs,
        }
    }
}

/// Our content process sandbox profile on Mac. As restrictive as possible.
#[cfg(target_os = "macos")]
pub fn content_process_sandbox_profile() -> Profile {
    use std::path::PathBuf;

    use embedder_traits::resources;
    use gaol::platform;

    let mut operations = vec![
        Operation::FileReadAll(PathPattern::Literal(PathBuf::from("/dev/urandom"))),
        Operation::FileReadAll(PathPattern::Subpath(PathBuf::from("/Library/Fonts"))),
        Operation::FileReadAll(PathPattern::Subpath(PathBuf::from("/System/Library/Fonts"))),
        Operation::FileReadAll(PathPattern::Subpath(PathBuf::from(
            "/System/Library/Frameworks/ApplicationServices.framework",
        ))),
        Operation::FileReadAll(PathPattern::Subpath(PathBuf::from(
            "/System/Library/Frameworks/CoreGraphics.framework",
        ))),
        Operation::FileReadMetadata(PathPattern::Literal(PathBuf::from("/"))),
        Operation::FileReadMetadata(PathPattern::Literal(PathBuf::from("/Library"))),
        Operation::FileReadMetadata(PathPattern::Literal(PathBuf::from("/System"))),
        Operation::FileReadMetadata(PathPattern::Literal(PathBuf::from("/etc"))),
        Operation::SystemInfoRead,
        Operation::PlatformSpecific(platform::macos::Operation::MachLookup(
            b"com.apple.FontServer".to_vec(),
        )),
    ];

    operations.extend(
        resources::sandbox_access_files()
            .into_iter()
            .map(|p| Operation::FileReadAll(PathPattern::Literal(p))),
    );
    operations.extend(
        resources::sandbox_access_files_dirs()
            .into_iter()
            .map(|p| Operation::FileReadAll(PathPattern::Subpath(p))),
    );

    Profile::new(operations).expect("Failed to create sandbox profile!")
}

/// Our content process sandbox profile on Linux. As restrictive as possible.
#[cfg(all(
    not(target_os = "macos"),
    not(target_os = "windows"),
    not(target_os = "ios"),
    not(target_os = "android"),
    not(target_env = "ohos"),
    not(target_os = "silica"),
    not(target_arch = "arm"),
    not(target_arch = "aarch64"),
    not(target_arch = "riscv32"),
    not(target_arch = "riscv64")
))]
pub fn content_process_sandbox_profile() -> Profile {
    use std::path::PathBuf;

    use embedder_traits::resources;

    let mut operations = vec![Operation::FileReadAll(PathPattern::Literal(PathBuf::from(
        "/dev/urandom",
    )))];

    operations.extend(
        resources::sandbox_access_files()
            .into_iter()
            .map(|p| Operation::FileReadAll(PathPattern::Literal(p))),
    );
    operations.extend(
        resources::sandbox_access_files_dirs()
            .into_iter()
            .map(|p| Operation::FileReadAll(PathPattern::Subpath(p))),
    );

    Profile::new(operations).expect("Failed to create sandbox profile!")
}

#[cfg(any(
    target_os = "windows",
    target_os = "ios",
    target_os = "android",
    target_env = "ohos",
    target_os = "silica",
    target_arch = "arm",
    target_arch = "riscv32",
    target_arch = "riscv64",

    // exclude apple arm devices
    all(target_arch = "aarch64", not(target_os = "macos"))
))]
pub fn content_process_sandbox_profile() {
    log::error!("Sandboxed multiprocess is not supported on this platform.");
    process::exit(1);
}

#[cfg(any(
    target_os = "windows",
    target_os = "android",
    target_env = "ohos",
    target_arch = "arm",
    target_arch = "aarch64",
    target_arch = "riscv32",
    target_arch = "riscv64"
))]
pub fn spawn_multiprocess(
    content: UnprivilegedContent,
) -> Result<crate::process_manager::Process, ipc_channel::IpcError> {
    use ipc_channel::ipc::{IpcOneShotServer, IpcSender};
    // Note that this function can panic, due to process creation,
    // avoiding this panic would require a mechanism for dealing
    // with low-resource scenarios.
    let (server, token) = IpcOneShotServer::<IpcSender<UnprivilegedContent>>::new()
        .expect("Failed to create IPC one-shot server.");

    let path_to_self = env::current_exe().expect("Failed to get current executor.");
    let mut child_process = process::Command::new(path_to_self);
    setup_common(&mut child_process, token);

    #[allow(clippy::zombie_processes)]
    let child = child_process
        .spawn()
        .expect("Failed to start unsandboxed child process!");

    let (_receiver, sender) = server.accept().expect("Server failed to accept.");
    sender.send(content)?;

    Ok(crate::process_manager::Process::Unsandboxed(child))
}

#[cfg(all(
    not(target_os = "windows"),
    not(target_os = "ios"),
    not(target_os = "android"),
    not(target_env = "ohos"),
    not(target_os = "silica"),
    not(target_arch = "arm"),
    not(target_arch = "aarch64"),
    not(target_arch = "riscv32"),
    not(target_arch = "riscv64")
))]
pub fn spawn_multiprocess(
    content: UnprivilegedContent,
) -> Result<crate::process_manager::Process, ipc_channel::IpcError> {
    use gaol::sandbox::{self, Sandbox, SandboxMethods};
    use ipc_channel::ipc::{IpcOneShotServer, IpcSender};

    // TODO: Move this impl out of the function. It is only currently here to avoid
    // duplicating the feature flagging.
    #[allow(non_local_definitions)]
    impl CommandMethods for gaol::sandbox::Command {
        fn arg<T>(&mut self, arg: T)
        where
            T: AsRef<OsStr>,
        {
            self.arg(arg);
        }

        fn env<T, U>(&mut self, key: T, val: U)
        where
            T: AsRef<OsStr>,
            U: AsRef<OsStr>,
        {
            self.env(key, val);
        }
    }

    // Note that this function can panic, due to process creation,
    // avoiding this panic would require a mechanism for dealing
    // with low-resource scenarios.
    let (server, token) = IpcOneShotServer::<IpcSender<UnprivilegedContent>>::new()
        .expect("Failed to create IPC one-shot server.");

    // If there is a sandbox, use the `gaol` API to create the child process.
    let process = if content.opts().sandbox {
        let mut command = sandbox::Command::me().expect("Failed to get current sandbox.");
        setup_common(&mut command, token);

        let profile = content_process_sandbox_profile();
        crate::process_manager::Process::Sandboxed(
            Sandbox::new(profile)
                .start(&mut command)
                .expect("Failed to start sandboxed child process!")
                .pid as u32,
        )
    } else {
        let path_to_self = env::current_exe().expect("Failed to get current executor.");
        let mut child_process = process::Command::new(path_to_self);
        setup_common(&mut child_process, token);

        crate::process_manager::Process::Unsandboxed(
            child_process
                .spawn()
                .expect("Failed to start unsandboxed child process!"),
        )
    };

    let (_receiver, sender) = server.accept().expect("Server failed to accept.");
    sender.send(content)?;

    Ok(process)
}

#[cfg(target_os = "silica")]
#[expect(unsafe_code)]
fn load_silica_interp() -> Vec<u8> {
    use silica_native::{grant_slot, inspect_slot, CapHandle, NativeChannel, ObjectType, PeerMem};
    use silica_pkg::app::SLOT_LOADER;
    use silica_protocols::pkg::loader;

    let loader_cap = grant_slot(SLOT_LOADER);
    if !matches!(inspect_slot(loader_cap), Some((ObjectType::Endpoint, _))) {
        return Vec::new();
    }
    let mut client = loader::Client::<NativeChannel, CapHandle>::from(NativeChannel::new(loader_cap));
    let Ok(reply) = client.load("ld-silica.so") else {
        return Vec::new();
    };
    let Some(mem) = PeerMem::map(reply.frame, false) else {
        return Vec::new();
    };
    let len = (reply.len as usize).min(mem.len());
    // SAFETY: `PeerMem` maps `mem.len()` readable bytes for the duration of `mem`.
    unsafe { std::slice::from_raw_parts(mem.as_ptr(), len) }.to_vec()
}

#[cfg(target_os = "silica")]
pub fn spawn_multiprocess(
    content: UnprivilegedContent,
) -> Result<crate::process_manager::Process, ipc_channel::IpcError> {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::OnceLock;

    use ipc_channel::ipc::{IpcOneShotServer, IpcSender};
    use ipc_channel::platform::silica::{close_oneshot_server, oneshot_server_endpoint};
    use silica_native::{
        grant_slot, inspect_slot, rights, sched_cap, sched_count, CapHandle,
        ChildProc, ChildSpecEx, ChildWatch, NativeGrant, ObjectType, PreparedImage,
    };
    use silica_pkg::app::SLOT_LOADER;

    struct CachedContentImage {
        prepared: PreparedImage,
        interp: Vec<u8>,
    }

    static NEXT_CONTENT_ID: AtomicU32 = AtomicU32::new(1);
    static CONTENT_IMAGE: OnceLock<Option<CachedContentImage>> = OnceLock::new();

    let (server, token) = IpcOneShotServer::<IpcSender<UnprivilegedContent>>::new()
        .expect("Failed to create Silica IPC one-shot server.");

    let ep_slot = oneshot_server_endpoint(&token)
        .expect("Silica IPC one-shot server must own a kernel Endpoint.");

    let cached = CONTENT_IMAGE.get_or_init(|| {
        let image = std::fs::read("/bundle/bin/servoshell").ok()?;
        let prepared = PreparedImage::new(&image)?;
        let interp = load_silica_interp();
        Some(CachedContentImage { prepared, interp })
    });

    let id = NEXT_CONTENT_ID.fetch_add(1, Ordering::Relaxed);
    let mut extra_sched = Vec::new();
    let total_sched = sched_count();
    for idx in 1..total_sched {
        if let Some(cap) = sched_cap(idx) {
            extra_sched.push(cap);
        }
    }

    // Zero ambient authority: child receives ONLY the bootstrap IPC Endpoint in
    // grant slot 0 and the read-only signed library loader (`SLOT_LOADER`) so
    // `ld-silica.so` can map `libc.so` / `libc++.so.1` (no UI, GPU, net, fs,
    // audio, camera, or picker capabilities).
    let mut grants = [NativeGrant::none(); (SLOT_LOADER as usize) + 1];
    grants[0] = NativeGrant::lend(ep_slot, rights::ALL);
    let loader_cap = grant_slot(SLOT_LOADER);
    let grant_len = if matches!(inspect_slot(loader_cap), Some((ObjectType::Endpoint, _))) {
        grants[SLOT_LOADER as usize] = NativeGrant::lend(loader_cap, rights::CALL);
        grants.len()
    } else {
        1
    };
    let opts = format!("arg=--content-process arg={token}");

    // A child that ends before it connects would leave `accept` waiting.
    let server_sends = CapHandle::derive(ep_slot, rights::WRITE, 0).ok_or_else(|| {
        ipc_channel::IpcError::Io(std::io::ErrorKind::OutOfMemory.into())
    })?;
    let watch = ChildWatch::new(move |end| {
        log::warn!("Content process {id} ended: {end:?}");
        close_oneshot_server(&server_sends);
    })
    .map_err(ipc_channel::IpcError::Io)?;

    let child = if let Some(img) = cached.as_ref() {
        let spec = ChildSpecEx {
            image: &[],
            prepared: Some(&img.prepared),
            interp: &img.interp,
            mem_bits: 27,    // 128 MiB content process Untyped budget
            aspace_bits: 20, // 1 MiB page-table budget
            space_bits: 12,  // 4096 CapSpace slots
            stack_bits: 20,  // 1 MiB main thread stack
            isolated: true,  // ASPACE_ISOLATED hardware isolation
            id: id as u64,
            exit_ep: watch.endpoint(),
            fault_ep: watch.endpoint(),
            sched_cap: sched_cap(0).unwrap_or(0),
            sched_extra: &extra_sched,
            grants: &grants[..grant_len],
            args: [0; 8],
            options: opts.as_bytes(),
        };
        ChildProc::spawn_ex(&spec)
    } else {
        Err(std::io::ErrorKind::NotFound.into())
    }
    .map_err(ipc_channel::IpcError::Io)?;

    let (_receiver, sender) = server.accept()?;
    sender.send(content)?;

    Ok(crate::process_manager::Process::SilicaIsolated {
        id,
        child: Some((child, watch)),
    })
}

#[cfg(target_os = "ios")]
pub fn spawn_multiprocess(_content: UnprivilegedContent) -> Result<Process, Error> {
    log::error!("Multiprocess is not supported on iOS.");
    process::exit(1);
}

fn setup_common<C: CommandMethods>(command: &mut C, token: String) {
    C::arg(command, "--content-process");
    C::arg(command, token);

    if let Ok(value) = env::var("RUST_BACKTRACE") {
        C::env(command, "RUST_BACKTRACE", value);
    }

    if let Ok(value) = env::var("RUST_LOG") {
        C::env(command, "RUST_LOG", value);
    }
}

/// A trait to unify commands launched as multiprocess with or without a sandbox.
trait CommandMethods {
    /// A command line argument.
    fn arg<T>(&mut self, arg: T)
    where
        T: AsRef<OsStr>;

    /// An environment variable.
    fn env<T, U>(&mut self, key: T, val: U)
    where
        T: AsRef<OsStr>,
        U: AsRef<OsStr>;
}

impl CommandMethods for process::Command {
    fn arg<T>(&mut self, arg: T)
    where
        T: AsRef<OsStr>,
    {
        self.arg(arg);
    }

    fn env<T, U>(&mut self, key: T, val: U)
    where
        T: AsRef<OsStr>,
        U: AsRef<OsStr>,
    {
        self.env(key, val);
    }
}
