// Copyright 2019-2023 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

//! Voidger Phase 0 fork of 2.4.3 macos.rs:
//! exclusive flock is the ownership bit (taken before bind); Unix socket is IPC
//! only. Fail closed if the lock cannot be taken and a live owner cannot be
//! notified. Socket lives in the process temp dir (per-user on Darwin).
//!
//! `File::try_lock` requires **Rust 1.89**. The upstream crate metadata still
//! declares rust-version 1.77.2; that floor is wrong for this flock path.
//! Voidger already requires 1.89, so the probe builds here. A future upstream
//! PR must raise MSRV or avoid `try_lock`.

use std::{
    fs::{File, OpenOptions, TryLockError},
    io::{BufWriter, Error, ErrorKind, Write},
    os::unix::net::{UnixListener as StdUnixListener, UnixStream},
    path::PathBuf,
    time::Duration,
};

#[cfg(feature = "semver")]
use crate::semver_compat::semver_compat_string;
use crate::SingleInstanceCallback;
use tauri::{
    plugin::{self, TauriPlugin},
    AppHandle, Config, Manager, RunEvent, Runtime,
};
use tokio::io::AsyncReadExt;

const NOTIFY_RETRY_SLICES: u32 = 20;
const NOTIFY_RETRY_MS: u64 = 25;

#[allow(dead_code)] // held so the exclusive flock lives with the primary
struct SocketLock(File);

pub fn init<R: Runtime>(cb: Box<SingleInstanceCallback<R>>) -> TauriPlugin<R> {
    plugin::Builder::new("single-instance")
        .setup(|app, _api| {
            let socket = socket_path(app.config(), app.package_info());
            claim_or_forward(&socket, app, cb)
        })
        .on_event(|app, event| {
            if let RunEvent::Exit = event {
                destroy(app);
            }
        })
        .build()
}

pub fn destroy<R: Runtime, M: Manager<R>>(manager: &M) {
    let socket = socket_path(manager.config(), manager.package_info());
    socket_cleanup(&socket);
    // SocketLock drops with the process / manage state and releases flock.
}

fn socket_path(config: &Config, _package_info: &tauri::PackageInfo) -> PathBuf {
    let identifier = config.identifier.replace(['.', '-'].as_ref(), "_");

    #[cfg(feature = "semver")]
    let identifier = format!(
        "{identifier}_{}",
        semver_compat_string(&_package_info.version),
    );

    let mut path = std::env::temp_dir();
    path.push(format!("{identifier}_si.sock"));
    path
}

fn lock_path(socket: &PathBuf) -> PathBuf {
    let mut path = socket.clone();
    path.set_extension("sock.lock");
    path
}

fn socket_cleanup(socket: &PathBuf) {
    let _ = std::fs::remove_file(socket);
}

fn notify_singleton(socket: &PathBuf) -> Result<(), Error> {
    let stream = UnixStream::connect(socket)?;
    let mut bf = BufWriter::new(&stream);
    let cwd = std::env::current_dir()
        .unwrap_or_default()
        .to_str()
        .unwrap_or_default()
        .to_string();
    bf.write_all(cwd.as_bytes())?;
    bf.write_all(b"\0\0")?;
    let args_joined = std::env::args().collect::<Vec<String>>().join("\0");
    bf.write_all(args_joined.as_bytes())?;
    bf.flush()?;
    drop(bf);
    Ok(())
}

fn notify_or_exit(socket: &PathBuf) {
    for _ in 0..NOTIFY_RETRY_SLICES {
        match notify_singleton(socket) {
            Ok(()) => std::process::exit(0),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {
                std::thread::sleep(Duration::from_millis(NOTIFY_RETRY_MS));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(NOTIFY_RETRY_MS)),
        }
    }
}

fn claim_or_forward<R: Runtime>(
    socket: &PathBuf,
    app: &AppHandle<R>,
    cb: Box<SingleInstanceCallback<R>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let lockfile = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(lock_path(socket))?;

    match lockfile.try_lock() {
        Ok(()) => {
            match notify_singleton(socket) {
                Ok(()) => {
                    // Live owner without the lock should not happen; still
                    // forward rather than dual-setup.
                    std::process::exit(0);
                }
                Err(e)
                    if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) =>
                {
                    socket_cleanup(socket);
                    let std_listener = StdUnixListener::bind(socket)?;
                    std_listener.set_nonblocking(true)?;
                    app.manage(SocketLock(lockfile));
                    listen_for_other_instances(std_listener, app.clone(), cb);
                    Ok(())
                }
                Err(e) => Err(Box::new(e)),
            }
        }
        Err(TryLockError::WouldBlock) => {
            notify_or_exit(socket);
            Err("single_instance lock held but owner did not accept".into())
        }
        Err(TryLockError::Error(e)) => Err(Box::new(e)),
    }
}

fn listen_for_other_instances<A: Runtime>(
    std_listener: StdUnixListener,
    app: AppHandle<A>,
    mut cb: Box<SingleInstanceCallback<A>>,
) {
    tauri::async_runtime::spawn(async move {
        let listener = match tokio::net::UnixListener::from_std(std_listener) {
            Ok(listener) => listener,
            Err(err) => {
                tracing::error!("single_instance failed to wrap unix listener: {err}");
                return;
            }
        };
        loop {
            match listener.accept().await {
                Ok((mut stream, _addr)) => {
                    let mut s = String::new();
                    match stream.read_to_string(&mut s).await {
                        Ok(_) => {
                            let (cwd, args) = s.split_once("\0\0").unwrap_or_default();
                            let args: Vec<String> = args.split('\0').map(String::from).collect();
                            cb(app.app_handle(), args, cwd.to_string());
                        }
                        Err(e) => {
                            tracing::debug!("single_instance failed to be notified: {e}")
                        }
                    }
                }
                Err(err) => {
                    tracing::debug!("single_instance failed to be notified: {}", err);
                    continue;
                }
            }
        }
    });
}
