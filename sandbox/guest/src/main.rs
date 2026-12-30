//! The guest side of the sandbox. As PID 1 it mounts the filesystems, brings
//! up loopback (the only interface; the VM has no network device), and runs the
//! agent: a vsock server on port 52 that runs commands and moves files for the
//! kernel, one JSON request per connection. It holds no credentials.
//!
//! Booted for a contract check (`magnus.check=1` on the kernel command line),
//! it mounts the workspace without exec, gives commands a fresh home instead
//! of /workspace, and has Python ignore user site-packages and put paths from
//! outside the image after the image's own (`sitecustomize.py` in the image),
//! so the checking tool is the image's, never one the work put there.

mod browser;
mod display_pool;
mod files;
mod leftovers;
mod semantic;

use files::Files;

use base64::Engine;
use magnus_computerd_proto::guest::GuestRequest;
use serde_json::{json, Value};
use std::ffi::CString;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MAX_LISTED_ENTRIES: usize = 5_000;
const PORT: u32 = 52;
/// The desktop, for a takeover through the host's broker.
const DISPLAY_PORT: u32 = 5900;
const VNC_PORT: u16 = 5901;
const VNC_CONNECT_TRIES: u32 = 50;
const VNC_CONNECT_WAIT_MS: std::time::Duration = std::time::Duration::from_millis(100);
const MAX_OUT: usize = 200_000;
/// What a command's own `timeout_s` is held between.
const MIN_EXEC_TIMEOUT_SECONDS: u64 = 1;
const MAX_EXEC_TIMEOUT_SECONDS: u64 = 3600;
/// How long a command's output is still read after it exits.
const OUTPUT_GRACE_MS: Duration = Duration::from_millis(150);
const OUTPUT_POLL_MS: Duration = Duration::from_millis(2);
const MIN_ENTROPY_BYTES: usize = 32;
const NET_DEVICE: &[u8] = b"eth0";
const GUEST_ADDRESS: [u8; 4] = [10, 200, 0, 2];
const GUEST_NETMASK: [u8; 4] = [255, 255, 255, 252];
const PROXY_URL: &str = "http://10.200.0.1:3128";
const ARPHRD_ETHER: libc::sa_family_t = 1;
/// `_IOWR('X', 119, int)` and `_IOWR('X', 120, int)` from linux/fs.h.
const FIFREEZE: u64 = 0xC004_5877;
const FITHAW: u64 = 0xC004_5878;
/// A host that froze the volume and went away cannot leave it frozen.
const MAX_FREEZE_SECS: Duration = Duration::from_secs(120);
const OVERLAY_DRIVE: &str = "/dev/vdc";
const ERASE_BUFFER_BYTES: usize = 1 << 20;
const FREE_SPACE_FILE: &str = "/workspace/.magnus-free-space";
const ZERO_FLUSH_BYTES: u64 = 64 * 1024 * 1024;
const ZERO_LAST_WRITE_BYTES: usize = 4096;
const VOLUME_RESERVE_FILE: &str = "/sys/fs/ext4/vdb/reserved_clusters";
/// `_IOW('R', 0x03, int[2])` and `_IO('R', 0x07)` from linux/random.h.
const RNDADDENTROPY: u64 = 0x4008_5203;
const RNDRESEEDCRNG: u64 = 0x5207;
const EXEC_POLL_MS: Duration = Duration::from_millis(20);
const FORK_RETRY_S: Duration = Duration::from_secs(1);

fn mount(src: &str, target: &str, fstype: &str, flags: libc::c_ulong, data: &str) {
    let _ = std::fs::create_dir_all(target);
    let (Ok(s), Ok(t), Ok(f), Ok(d)) = (CString::new(src), CString::new(target), CString::new(fstype), CString::new(data)) else {
        eprintln!("magnus-guest: mount {target}: nul byte in argument");
        return;
    };
    let rc = unsafe { libc::mount(s.as_ptr(), t.as_ptr(), f.as_ptr(), flags, d.as_ptr() as *const libc::c_void) };
    if rc != 0 {
        eprintln!("magnus-guest: mount {target}: {}", std::io::Error::last_os_error());
    }
}

/// The ifreq of `eth0`, or nothing on a VM with no network (a helper, a sandbox).
fn interface(name: &[u8]) -> Option<libc::ifreq> {
    if !std::path::Path::new("/sys/class/net").join(std::str::from_utf8(name).ok()?).exists() {
        return None;
    }
    let mut req: libc::ifreq = unsafe { std::mem::zeroed() };
    for (i, b) in name.iter().enumerate() {
        req.ifr_name[i] = *b as libc::c_char;
    }
    Some(req)
}

fn sockaddr_in(address: [u8; 4]) -> libc::sockaddr {
    let v4 = libc::sockaddr_in { sin_family: libc::AF_INET as libc::sa_family_t, sin_port: 0, sin_addr: libc::in_addr { s_addr: u32::from_ne_bytes(address) }, sin_zero: [0; 8] };
    unsafe { std::mem::transmute(v4) }
}

fn set_up(fd: i32, req: &mut libc::ifreq, up: bool) -> bool {
    unsafe {
        if libc::ioctl(fd, libc::SIOCGIFFLAGS as _, &mut *req as *mut libc::ifreq) != 0 {
            return false;
        }
        if up {
            req.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short;
        } else {
            req.ifr_ifru.ifru_flags &= !(libc::IFF_UP as libc::c_short);
        }
        libc::ioctl(fd, libc::SIOCSIFFLAGS as _, &mut *req as *mut libc::ifreq) == 0
    }
}

/// The address of the one network there is. The only other thing on it is
/// the gateway, where the proxy's forwarder listens.
fn network_up() {
    let Some(mut req) = interface(NET_DEVICE) else { return };
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        if fd < 0 {
            return;
        }
        req.ifr_ifru.ifru_addr = sockaddr_in(GUEST_ADDRESS);
        libc::ioctl(fd, libc::SIOCSIFADDR as _, &req);
        req.ifr_ifru.ifru_netmask = sockaddr_in(GUEST_NETMASK);
        libc::ioctl(fd, libc::SIOCSIFNETMASK as _, &req);
        set_up(fd, &mut req, true);
        libc::close(fd);
    }
}

/// A restored VM must not share its MAC with the one it was saved from.
fn set_mac(mac: &str) -> bool {
    let bytes: Vec<u8> = mac.split(':').filter_map(|p| u8::from_str_radix(p, 16).ok()).collect();
    let Some(mut req) = interface(NET_DEVICE) else { return true };
    if bytes.len() != 6 {
        return false;
    }
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        if fd < 0 {
            return false;
        }
        let mut done = set_up(fd, &mut req, false);
        let mut address: libc::sockaddr = std::mem::zeroed();
        address.sa_family = ARPHRD_ETHER;
        for (i, b) in bytes.iter().enumerate() {
            address.sa_data[i] = *b as libc::c_char;
        }
        req.ifr_ifru.ifru_hwaddr = address;
        done &= libc::ioctl(fd, libc::SIOCSIFHWADDR as _, &req) == 0;
        done &= set_up(fd, &mut req, true);
        libc::close(fd);
        done
    }
}

fn loopback_up() {
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        if fd < 0 {
            return;
        }
        let mut req: libc::ifreq = std::mem::zeroed();
        for (i, b) in b"lo\0".iter().enumerate() {
            req.ifr_name[i] = *b as libc::c_char;
        }
        if libc::ioctl(fd, libc::SIOCGIFFLAGS as _, &mut req) == 0 {
            req.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short;
            libc::ioctl(fd, libc::SIOCSIFFLAGS as _, &req);
        }
        libc::close(fd);
    }
}

fn freeze(frozen: bool) -> Value {
    use std::os::fd::AsRawFd;
    let Ok(volume) = std::fs::File::open("/workspace") else { return json!({ "error": "no volume" }) };
    let request = if frozen { FIFREEZE } else { FITHAW };
    if unsafe { libc::ioctl(volume.as_raw_fd(), request as _, 0) } != 0 {
        return json!({ "error": format!("{}", std::io::Error::last_os_error()) });
    }
    if frozen {
        std::thread::spawn(|| {
            std::thread::sleep(MAX_FREEZE_SECS);
            let _ = freeze(false);
        });
    }
    json!({ "ok": true })
}

/// Zeroes and unlinks a file (`Files::erase`).
fn erase(files: &Files, path: &std::path::Path) -> Value {
    match files.erase(path) {
        Ok(()) => json!({ "ok": true, "path": path }),
        Err(e) => json!({ "error": format!("{}: {e}", path.display()) }),
    }
}

/// Writes zeros until the disk is full, flushing as it goes because the
/// host's unflushed pages count against this VM's memory. The last writes are
/// small, so the tail of the free space is reached too.
fn fill_with_zeros(file: &mut std::fs::File) -> std::io::Result<u64> {
    let zeros = vec![0u8; ERASE_BUFFER_BYTES];
    let (mut written, mut flushed, mut size) = (0u64, 0u64, ERASE_BUFFER_BYTES);
    loop {
        match file.write(&zeros[..size]) {
            Ok(0) => break,
            Ok(n) => {
                written += n as u64;
                if written - flushed >= ZERO_FLUSH_BYTES {
                    file.sync_data()?;
                    flushed = written;
                }
            }
            Err(e) if e.raw_os_error() == Some(libc::ENOSPC) && size > ZERO_LAST_WRITE_BYTES => {
                file.sync_data()?;
                size = ZERO_LAST_WRITE_BYTES;
            }
            Err(e) if e.raw_os_error() == Some(libc::ENOSPC) => break,
            Err(e) => return Err(e),
        }
    }
    file.sync_data()?;
    Ok(written)
}

/// Overwrites the volume's free blocks with zeros, then lets them go. ext4
/// holds back a reserve even from root, so that is opened for the fill.
fn zero_free() -> Value {
    let path = std::path::Path::new(FREE_SPACE_FILE);
    let reserve = std::fs::read_to_string(VOLUME_RESERVE_FILE);
    let opened = std::fs::write(VOLUME_RESERVE_FILE, "0");
    let filled = std::fs::File::create(path).and_then(|mut file| fill_with_zeros(&mut file));
    let removed = std::fs::remove_file(path);
    unsafe { libc::sync() };
    if let Ok(value) = &reserve {
        let _ = std::fs::write(VOLUME_RESERVE_FILE, value.trim());
    }
    match (filled, removed, opened) {
        (Ok(bytes), Ok(()), Ok(())) => json!({ "ok": true, "bytes": bytes }),
        (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => json!({ "error": format!("zeroing free space: {e}") }),
    }
}

/// A restored snapshot shares its clock, machine id, entropy and name with
/// every other restore of it until this runs. The values come from the host.
fn reset(unix_seconds: u64, machine_id: &str, hostname: &str, mac: &str, entropy_b64: &str) -> Value {
    let seconds = i64::try_from(unix_seconds).unwrap_or_default();
    let Ok(entropy) = base64::engine::general_purpose::STANDARD.decode(entropy_b64) else {
        return json!({ "error": "the entropy is not base64" });
    };
    if seconds <= 0 || machine_id.is_empty() || hostname.is_empty() || entropy.len() < MIN_ENTROPY_BYTES {
        return json!({ "error": "a reset needs the time, a machine id, a name and entropy" });
    }
    let clock = libc::timeval { tv_sec: seconds, tv_usec: 0 };
    if unsafe { libc::settimeofday(&clock, std::ptr::null()) } != 0 {
        return json!({ "error": format!("set the clock: {}", std::io::Error::last_os_error()) });
    }
    // The kernel mixes this into the generator and reseeds from it at once.
    let mut pool = Vec::with_capacity(8 + entropy.len());
    pool.extend_from_slice(&((entropy.len() * 8) as i32).to_ne_bytes());
    pool.extend_from_slice(&(entropy.len() as i32).to_ne_bytes());
    pool.extend_from_slice(&entropy);
    let reseeded = std::fs::File::options().write(true).open("/dev/urandom").map(|f| {
        use std::os::fd::AsRawFd;
        unsafe { libc::ioctl(f.as_raw_fd(), RNDADDENTROPY as _, pool.as_ptr()) == 0 && libc::ioctl(f.as_raw_fd(), RNDRESEEDCRNG as _) == 0 }
    });
    if !matches!(reseeded, Ok(true)) {
        return json!({ "error": "the guest's randomness was not reset" });
    }
    if !set_mac(mac) {
        return json!({ "error": "the guest's network identity was not reset" });
    }
    if std::fs::write("/etc/machine-id", format!("{machine_id}\n")).is_err() || std::fs::write("/proc/sys/kernel/hostname", hostname).is_err() {
        return json!({ "error": "the guest's identity was not reset" });
    }
    json!({ "ok": true })
}

fn check_vm() -> bool {
    std::fs::read_to_string("/proc/cmdline").is_ok_and(|c| c.split_whitespace().any(|a| a == "magnus.check=1"))
}

fn checked_mount(source: &str, target: &str, fstype: &str, flags: libc::c_ulong, data: &str) -> Result<(), String> {
    let c = |s: &str| CString::new(s).map_err(|e| e.to_string());
    let (src, tgt, fs, d) = (c(source)?, c(target)?, c(fstype)?, c(data)?);
    if unsafe { libc::mount(src.as_ptr(), tgt.as_ptr(), fs.as_ptr(), flags, d.as_ptr().cast()) } != 0 {
        return Err(format!("mount {target}: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

/// A computer's root: the read-only image with its own writable layer on top.
/// /dev comes along, and everything else is mounted over the new root.
fn overlay_root() -> Result<(), String> {
    checked_mount("tmpfs", "/mnt", "tmpfs", 0, "mode=700")?;
    for d in ["/mnt/drive", "/mnt/root"] {
        std::fs::create_dir(d).map_err(|e| format!("{d}: {e}"))?;
    }
    checked_mount(OVERLAY_DRIVE, "/mnt/drive", "ext4", 0, "")?;
    for d in ["/mnt/drive/upper", "/mnt/drive/work"] {
        std::fs::create_dir_all(d).map_err(|e| format!("{d}: {e}"))?;
    }
    checked_mount("overlay", "/mnt/root", "overlay", 0, "lowerdir=/,upperdir=/mnt/drive/upper,workdir=/mnt/drive/work")?;
    checked_mount("/dev", "/mnt/root/dev", "", libc::MS_MOVE, "")?;
    std::env::set_current_dir("/mnt/root").map_err(|e| format!("enter the new root: {e}"))?;
    let here = CString::new(".").map_err(|e| e.to_string())?;
    // The old root ends up stacked under the new one, then is let go.
    if unsafe { libc::syscall(libc::SYS_pivot_root, here.as_ptr(), here.as_ptr()) } != 0 {
        return Err(format!("pivot_root: {}", std::io::Error::last_os_error()));
    }
    if unsafe { libc::umount2(here.as_ptr(), libc::MNT_DETACH) } != 0 {
        return Err(format!("let go of the old root: {}", std::io::Error::last_os_error()));
    }
    std::env::set_current_dir("/").map_err(|e| format!("enter /: {e}"))
}

fn init() {
    mount("devtmpfs", "/dev", "devtmpfs", 0, "");
    if std::path::Path::new(OVERLAY_DRIVE).exists() {
        // Not worth running without: the apps and their replay assume it.
        if let Err(e) = overlay_root() {
            eprintln!("magnus-guest: the overlay did not mount: {e}");
            std::process::exit(1);
        }
    }
    mount("proc", "/proc", "proc", 0, "");
    mount("sysfs", "/sys", "sysfs", 0, "");
    mount("devpts", "/dev/pts", "devpts", 0, "");
    mount("tmpfs", "/tmp", "tmpfs", 0, "mode=1777");
    mount("tmpfs", "/run", "tmpfs", 0, "mode=755");
    if check_vm() {
        mount("/dev/vdb", "/workspace", "ext4", libc::MS_NOEXEC | libc::MS_NOSUID | libc::MS_NODEV, "");
    } else if checked_mount("/dev/vdb", "/workspace", "ext4", 0, "").is_err() {
        // A helper reading a hibernated computer's volume has it read-only,
        // and `noload` leaves its journal for the computer to replay.
        mount("/dev/vdb", "/workspace", "ext4", libc::MS_RDONLY, "noload");
    }
    loopback_up();
    network_up();
    let _ = std::fs::write("/proc/sys/kernel/hostname", "sandbox");
}

fn listen(port: u32) -> RawFd {
    unsafe {
        let fd = libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM, 0);
        assert!(fd >= 0, "vsock socket: {}", std::io::Error::last_os_error());
        let mut addr: libc::sockaddr_vm = std::mem::zeroed();
        addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
        addr.svm_port = port;
        addr.svm_cid = libc::VMADDR_CID_ANY;
        let rc = libc::bind(fd, &addr as *const _ as *const libc::sockaddr, std::mem::size_of::<libc::sockaddr_vm>() as u32);
        assert!(rc == 0, "vsock bind: {}", std::io::Error::last_os_error());
        assert!(libc::listen(fd, 64) == 0, "vsock listen");
        fd
    }
}

fn truncate(mut b: Vec<u8>) -> (String, bool) {
    let cut = b.len() > MAX_OUT;
    b.truncate(MAX_OUT);
    (String::from_utf8_lossy(&b).into_owned(), cut)
}

fn exec(command: &str, timeout_s: u64) -> Value {
    let timeout = Duration::from_secs(timeout_s.clamp(MIN_EXEC_TIMEOUT_SECONDS, MAX_EXEC_TIMEOUT_SECONDS));
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(command)
        .current_dir("/workspace")
        .env_clear()
        .env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
        .env("HOME", "/workspace")
        .env("LANG", "C.UTF-8")
        .env("DISPLAY", ":0")
        // The desktop's session bus, so an app started here takes its settings.
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/tmp/magnus-desktop/bus");
    // A guest with root can unset these, and is then left with no way out.
    if std::path::Path::new("/sys/class/net/eth0").exists() {
        for name in ["http_proxy", "https_proxy", "HTTP_PROXY", "HTTPS_PROXY"] {
            cmd.env(name, PROXY_URL);
        }
        cmd.env("SSL_CERT_FILE", "/etc/ssl/certs/ca-certificates.crt").env("REQUESTS_CA_BUNDLE", "/etc/ssl/certs/ca-certificates.crt");
    }
    if check_vm() {
        let _ = std::fs::create_dir_all("/tmp/home");
        cmd.env("HOME", "/tmp/home").env("PYTHONNOUSERSITE", "1").env("PYTHONSAFEPATH", "1").env("MAGNUS_CHECK", "1");
    }
    let mut child = match cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0).spawn() {
        Ok(c) => c,
        Err(e) => return json!({ "error": format!("could not start the shell: {e}") }),
    };
    // Read output as it comes; background processes may keep the pipes open
    // after the shell exits, so stop collecting shortly after it does.
    let collect = |mut r: Box<dyn Read + Send>| {
        let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let b = buf.clone();
        let reader = std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            while let Ok(n) = r.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                let mut g = b.lock().unwrap_or_else(|e| e.into_inner());
                if g.len() < MAX_OUT + 1 {
                    g.extend_from_slice(&chunk[..n]);
                }
            }
        });
        (buf, reader)
    };
    let (Some(stdout_pipe), Some(stderr_pipe)) = (child.stdout.take(), child.stderr.take()) else {
        return json!({ "error": "could not capture shell output" });
    };
    let (so, so_reader) = collect(Box::new(stdout_pipe));
    let (se, se_reader) = collect(Box::new(stderr_pipe));
    let start = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if start.elapsed() > timeout => {
                timed_out = true;
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                break child.wait().ok();
            }
            Ok(None) => std::thread::sleep(EXEC_POLL_MS),
            Err(_) => break None,
        }
    };
    wait_for_readers(&[so_reader, se_reader], OUTPUT_GRACE_MS);
    let (stdout, c1) = truncate(so.lock().unwrap_or_else(|e| e.into_inner()).clone());
    let (stderr, c2) = truncate(se.lock().unwrap_or_else(|e| e.into_inner()).clone());
    json!({
        "exit_code": status.and_then(|s| s.code()),
        "stdout": stdout, "stderr": stderr,
        "timed_out": timed_out, "truncated": c1 || c2
    })
}

/// Until the command's output has all been read, or `grace` has passed: a
/// background process the command started may hold its pipes open. Every
/// exec used to wait the whole grace, a screenshot's included.
fn wait_for_readers(readers: &[std::thread::JoinHandle<()>], grace: Duration) {
    let start = Instant::now();
    while start.elapsed() < grace && !readers.iter().all(|r| r.is_finished()) {
        std::thread::sleep(OUTPUT_POLL_MS);
    }
}

/// A directory's entries, for the person's file explorer. Links are shown
/// as themselves and never followed.
fn list_dir(files: &Files, path: &std::path::Path) -> Value {
    let dir = match files.read_dir(path) {
        Ok(d) => d,
        Err(e) => return json!({ "error": format!("{}: {e}", path.display()) }),
    };
    let mut entries: Vec<Value> = dir
        .flatten()
        .take(MAX_LISTED_ENTRIES)
        .filter_map(|e| {
            // An entry's own metadata: a link is not followed.
            let meta = e.metadata().ok()?;
            let modified = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
            Some(json!({ "name": e.file_name().to_string_lossy(), "dir": meta.is_dir(), "size": meta.len(), "modified": modified }))
        })
        .collect();
    entries.sort_by_key(|e| (!e["dir"].as_bool().unwrap_or(false), e["name"].as_str().unwrap_or_default().to_string()));
    json!({ "path": path, "entries": entries })
}

/// A request line, or the answer refusing it: an unknown op or a missing or
/// mistyped field is a bad request, never an empty path or a zero. A field
/// the guest does not know is ignored, so a newer sender still reaches it.
fn parse(line: &str) -> Result<GuestRequest, Value> {
    serde_json::from_str(line).map_err(|e| json!({ "error": format!("bad request: {e}") }))
}

/// The answer to one request line.
fn answer(line: &str) -> Value {
    parse(line).map_or_else(|refused| refused, handle)
}

fn handle(req: GuestRequest) -> Value {
    let b64 = base64::engine::general_purpose::STANDARD;
    // Files under /workspace are opened beneath it, never through a link out (files.rs).
    let files = Files::user();
    match req {
        GuestRequest::Ping => json!({ "ok": true }),
        GuestRequest::Reset { unix_seconds, machine_id, hostname, mac, entropy_b64 } => reset(unix_seconds, &machine_id, &hostname, &mac, &entropy_b64),
        GuestRequest::Freeze => freeze(true),
        GuestRequest::Thaw => freeze(false),
        GuestRequest::Erase { path } => erase(&files, &files.resolve(&path)),
        GuestRequest::Exec { command, timeout_s } => exec(&command, timeout_s),
        GuestRequest::Write { path, data_b64, append } => {
            let p = files.resolve(&path);
            let data = match b64.decode(data_b64) {
                Ok(d) => d,
                Err(e) => return json!({ "error": format!("bad base64: {e}") }),
            };
            match files.write(&p, &data, append == Some(true)) {
                Ok(()) => json!({ "ok": true, "path": p }),
                Err(e) => json!({ "error": format!("{}: {e}", p.display()) }),
            }
        }
        GuestRequest::Read { path, offset, length } => {
            let p = files.resolve(&path);
            match files.read(&p, offset, length) {
                Ok(d) => json!({ "data_b64": b64.encode(d), "path": p }),
                Err(e) => json!({ "error": format!("{}: {e}", p.display()) }),
            }
        }
        GuestRequest::ZeroFree => zero_free(),
        // The desktop is up before the boundary, so it is not the session's.
        GuestRequest::TakeoverBegin => {
            start_display();
            leftovers::begin(&leftovers::ProcFs, &leftovers::dirs())
        }
        GuestRequest::TakeoverEnd => leftovers::end(&leftovers::ProcFs, &leftovers::dirs()),
        GuestRequest::TakeoverLeftovers => leftovers::preview(&leftovers::ProcFs),
        GuestRequest::List { path } => list_dir(&files, &files.resolve(&path)),
        GuestRequest::Sync => {
            unsafe { libc::sync() };
            json!({ "ok": true })
        }
        GuestRequest::DisplayAlloc { run_id } => display_pool::alloc(&run_id),
        GuestRequest::DisplayRelease { display } => display_pool::release(&display),
        GuestRequest::DisplayList => display_pool::list(),
        GuestRequest::SemanticTree { display, max_nodes } => semantic::tree(&display, max_nodes),
        GuestRequest::SemanticAct { display, action, node_ref, text, keys } => semantic::act(&display, &action, node_ref.as_deref(), text.as_deref(), keys.as_deref()),
    }
}

/// Starts the desktop (the image's `magnus-desktop`, sandbox/desktop) and
/// its VNC server on the requested takeover display (`:0` by default, or an
/// active virtual display `:10..:25` written to `/tmp/magnus-takeover-display`),
/// listening on loopback only.
fn start_display() {
    let target_num =
        std::fs::read_to_string("/tmp/magnus-takeover-display").ok().and_then(|s| display_pool::parse_display(s.trim()).ok()).unwrap_or(display_pool::FOREGROUND_DISPLAY_NUM);
    let script = if target_num == display_pool::FOREGROUND_DISPLAY_NUM {
        DISPLAY_SCRIPT.to_string()
    } else {
        format!(
            "magnus-desktop virtual-start :{target_num} >/dev/null 2>&1; if pgrep -x x11vnc >/dev/null && [ \"$(cat /tmp/magnus-vnc-display 2>/dev/null)\" = \":{target_num}\" ]; then :; else pkill -x x11vnc >/dev/null 2>&1 || true; printf ':{target_num}' > /tmp/magnus-vnc-display; x11vnc -display :{target_num} -rfbport 5901 -localhost -nopw -forever -shared -bg -o /tmp/x11vnc.log >/dev/null 2>&1; fi"
        )
    };
    let _ = std::process::Command::new("sh").arg("-c").arg(script).status();
}

/// The X server's damage reports tell x11vnc at once what changed; without
/// them it finds changes by scanning the screen a few lines at a time. The
/// desktop has no compositor (sandbox/desktop/xfconf/xfwm4.xml), so the
/// reports are exact.
const DISPLAY_SCRIPT: &str = "export DISPLAY=:0; magnus-desktop start >/dev/null 2>&1; if pgrep -x x11vnc >/dev/null && [ \"$(cat /tmp/magnus-vnc-display 2>/dev/null)\" = \":0\" ]; then :; else pkill -x x11vnc >/dev/null 2>&1 || true; printf ':0' > /tmp/magnus-vnc-display; x11vnc -display :0 -rfbport 5901 -localhost -nopw -forever -shared -bg -o /tmp/x11vnc.log >/dev/null 2>&1; fi";

fn connect_vnc() -> Option<std::net::TcpStream> {
    (0..VNC_CONNECT_TRIES).find_map(|_| {
        std::net::TcpStream::connect(("127.0.0.1", VNC_PORT)).ok().or_else(|| {
            std::thread::sleep(VNC_CONNECT_WAIT_MS);
            None
        })
    })
}

/// Carries a takeover's bytes to the desktop, which only the host's relay can reach.
fn serve_display() {
    let lfd = listen(DISPLAY_PORT);
    loop {
        let fd = unsafe { libc::accept(lfd, std::ptr::null_mut(), std::ptr::null_mut()) };
        if fd < 0 {
            continue;
        }
        std::thread::spawn(move || {
            let host = unsafe { std::fs::File::from_raw_fd(fd) };
            start_display();
            let Some(vnc) = connect_vnc() else { return };
            // A key or a pointer move is a few bytes: send each at once.
            let _ = vnc.set_nodelay(true);
            let (Ok(mut host_in), Ok(mut vnc_in)) = (host.try_clone(), vnc.try_clone()) else { return };
            let (mut host_out, mut vnc_out) = (host, vnc);
            let up = std::thread::spawn(move || {
                let _ = std::io::copy(&mut host_in, &mut vnc_in);
            });
            let _ = std::io::copy(&mut vnc_out, &mut host_out);
            let _ = up.join();
        });
    }
}

fn serve() {
    if browser::is_browser_vm() {
        return browser::serve();
    }
    std::thread::spawn(serve_display);
    let lfd = listen(PORT);
    loop {
        let fd = unsafe { libc::accept(lfd, std::ptr::null_mut(), std::ptr::null_mut()) };
        if fd < 0 {
            continue;
        }
        std::thread::spawn(move || {
            let stream = unsafe { std::fs::File::from_raw_fd(fd) };
            let mut line = String::new();
            let mut r = BufReader::new(&stream);
            if r.read_line(&mut line).is_err() {
                return;
            }
            let resp = answer(&line);
            let mut w = &stream;
            let _ = w.write_all(format!("{resp}\n").as_bytes());
        });
    }
}

fn main() {
    if std::process::id() != 1 {
        serve();
        return;
    }
    init();
    loop {
        match unsafe { libc::fork() } {
            0 => {
                serve();
                std::process::exit(0);
            }
            pid if pid > 0 => {
                // Reap everything, including orphans reparented to PID 1; start
                // the agent again if it dies.
                loop {
                    let mut st = 0;
                    let got = unsafe { libc::waitpid(-1, &mut st, 0) };
                    if got == pid {
                        break;
                    }
                }
            }
            _ => std::thread::sleep(FORK_RETRY_S),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_commands_output_comes_back_as_soon_as_it_is_read() {
        let read = std::thread::spawn(|| {});
        let started = Instant::now();
        wait_for_readers(&[read], OUTPUT_GRACE_MS);
        assert!(started.elapsed() < OUTPUT_GRACE_MS / 2, "a finished command waited out the grace");
        // A background process holding the pipes is waited for no longer.
        let held = std::thread::spawn(|| std::thread::sleep(OUTPUT_GRACE_MS * 4));
        let started = Instant::now();
        wait_for_readers(&[held], OUTPUT_GRACE_MS);
        let waited = started.elapsed();
        assert!(waited >= OUTPUT_GRACE_MS && waited < OUTPUT_GRACE_MS * 3, "{waited:?}");
    }

    /// Every request line the senders write (computerd-proto's tests hold
    /// each typed request to its line).
    const GUEST_LINES: &str = include_str!("../../../crates/computerd-proto/guest_lines.jsonl");

    #[test]
    fn every_line_a_sender_writes_is_understood() {
        let lines: Vec<&str> = GUEST_LINES.lines().collect();
        assert!(lines.len() >= 16, "the lines file is missing ops");
        for line in lines {
            assert!(parse(line).is_ok(), "{line}: {:?}", parse(line));
        }
        // A field from a newer server is ignored, not refused.
        assert_eq!(parse(r#"{"op":"read","path":"/workspace/a","from_a_newer_server":1}"#), Ok(GuestRequest::read("/workspace/a")));
    }

    /// Before, each missing field became "" or 0 and the op went ahead: a
    /// read with no path read "" (/workspace itself), a list with no path
    /// listed /workspace, a write with no data emptied the file, and an exec
    /// with no command ran an empty shell and said it succeeded.
    #[test]
    fn a_request_missing_a_field_is_refused_not_defaulted() {
        for line in [
            r#"{"op":"read"}"#,
            r#"{"op":"read","pth":"/workspace/a"}"#,
            r#"{"op":"list"}"#,
            r#"{"op":"erase"}"#,
            r#"{"op":"write","path":"/nonexistent/a"}"#,
            r#"{"op":"exec","timeout_s":5}"#,
            r#"{"op":"exec","command":"true","timeout_s":"soon"}"#,
            r#"{"op":"reset","unix_seconds":1}"#,
            r#"{"op":"no_such_op"}"#,
            r#"{"path":"/workspace/a"}"#,
            "not json",
        ] {
            let refused = answer(line);
            assert!(refused["error"].as_str().is_some_and(|e| e.starts_with("bad request: ")), "{line}: {refused}");
        }
    }

    /// The file explorer showed an empty /workspace on a running computer
    /// holding files (acceptance, desktop_screens, 0.2.6-test.313).
    #[test]
    fn a_listing_shows_what_the_folder_holds() {
        let dir = std::env::temp_dir().join(format!("magnus-guest-listing-shown-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("note.txt"), b"first").unwrap();
        let listed = list_dir(&Files::at(&dir), &dir);
        let names: Vec<&str> = listed["entries"].as_array().unwrap().iter().filter_map(|e| e["name"].as_str()).collect();
        assert_eq!(names, ["docs", "note.txt"], "{listed}");
        assert_eq!(listed["entries"][1]["size"], 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_screen_server_uses_the_x_servers_damage_reports_and_stays_local() {
        assert!(!DISPLAY_SCRIPT.contains("-noxdamage"), "x11vnc scans for changes instead of being told");
        assert!(DISPLAY_SCRIPT.contains("-localhost"), "the screen server listens beyond the guest");
    }
}
