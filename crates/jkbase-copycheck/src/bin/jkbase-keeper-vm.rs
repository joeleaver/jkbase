//! Starts the microVM in which a copy of a backup is opened, once per connection, for the
//! keeper (docs/keeper.md, "The check VM").
//!
//! systemd is the jailer: `jkbase-keeper-check@.service` runs this as a throwaway user in an
//! empty root directory, into which it binds only what the VM is made of, with `/dev/kvm`, no
//! network and no capability. Nothing here is root, and nothing here holds a key. The keeper
//! passes the VM's drives as open descriptors, so there is no path to hand over or to get wrong,
//! and what a hostile guest could reach if it broke out of Firecracker is this one copy.

use anyhow::{Context, Result, bail, ensure};
use jkbase_common::copy_check::{CONSOLE_MAX, End, Order, Reply};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[path = "../reap.rs"]
mod reap;
use reap::reap;

/// Where the unit puts them.
const FIRECRACKER: &str = "/check/firecracker";
const KERNEL: &str = "/check/vmlinux";
const IMAGE: &str = "/check/check.ext4";
const LAYERS: &str = "/layers";

/// How long Firecracker may take to be gone once its console is closed.
const GOING: Duration = Duration::from_secs(30);

/// `reboot=k` ends the VM when the guest restarts, `panic=1` when it dies.
const BOOT_ARGS: &str = "console=ttyS0 reboot=k panic=1 pci=off quiet loglevel=3 init=/init";

fn main() {
    // SAFETY: systemd hands us the accepted connection as standard input; it is ours alone.
    let mut keeper = unsafe { UnixStream::from_raw_fd(0) };
    let (end, console) = match receive(&keeper).and_then(|(o, drives)| run(&keeper, &o, &drives)) {
        Ok(ended) => ended,
        Err(e) => (End::Failed(format!("{e:#}")), String::new()),
    };
    let mut line = serde_json::to_vec(&Reply { end, console }).expect("plain data");
    line.push(b'\n');
    let _ = keeper.write_all(&line);
}

struct Drives {
    copy: OwnedFd,
    question: OwnedFd,
    answer: OwnedFd,
    scratch: OwnedFd,
}

/// The order and its four descriptors, sent as one message.
fn receive(keeper: &UnixStream) -> Result<(Order, Drives)> {
    keeper.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut buf = [0u8; 1024];
    // Room for one descriptor more than wanted. u64s, for the alignment of a cmsghdr.
    let mut control = [0u64; 8];
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    let mut fds = Vec::new();
    // SAFETY: `msg` points at buffers that outlive the call, with their true lengths. The
    // kernel fills in whole control messages; each descriptor in them is new and ours.
    let (n, flags) = unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = std::mem::size_of_val(&control) as _;
        let n = libc::recvmsg(keeper.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC);
        if n < 0 {
            return Err(std::io::Error::last_os_error()).context("no order came");
        }
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let len = (*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                let data = libc::CMSG_DATA(c).cast::<RawFd>();
                for i in 0..len / size_of::<RawFd>() {
                    fds.push(OwnedFd::from_raw_fd(data.add(i).read_unaligned()));
                }
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
        (n as usize, msg.msg_flags)
    };
    ensure!(
        flags & libc::MSG_CTRUNC == 0 && buf[..n].ends_with(b"\n"),
        "an order cut short"
    );
    let order = serde_json::from_slice(&buf[..n]).context("the order")?;
    let Ok([copy, question, answer, scratch]) = <[OwnedFd; 4]>::try_from(fds) else {
        bail!("an order comes with four descriptors");
    };
    let drives = Drives {
        copy,
        question,
        answer,
        scratch,
    };
    Ok((order, drives))
}

/// Make `fd` survive into Firecracker, and name it as a path there.
fn pass(fd: &OwnedFd) -> Result<String> {
    // SAFETY: a descriptor we own; no memory is passed.
    let r = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, 0) };
    ensure!(r == 0, "fcntl: {}", std::io::Error::last_os_error());
    Ok(format!("/proc/self/fd/{}", fd.as_raw_fd()))
}

/// The base and `runtime`'s layer: what a database or mailbox restored on this host now would
/// run from.
fn layers(dir: &Path, runtime: &str) -> Result<[String; 2]> {
    let text = std::fs::read(dir.join("platform.json")).context("the layers' platform.json")?;
    let v: Value = serde_json::from_slice(&text).context("the layers' platform.json")?;
    let file = |v: &Value| -> Result<String> {
        let name = v["file"].as_str().context("platform.json names no layer")?;
        ensure!(
            !name.contains('/') && name.ends_with(".erofs"),
            "an odd layer name {name:?}"
        );
        Ok(dir.join(name).display().to_string())
    };
    Ok([file(&v["base"])?, file(&v["runtimes"][runtime])?])
}

/// Whose layers the guest needs.
fn runtime(order: &Order) -> Option<&'static str> {
    match order {
        Order { mail: true, .. } => Some("stalwart"),
        Order { database: true, .. } => Some("rhypedb"),
        _ => None,
    }
}

/// `store`: where this host has its layers.
fn vm(order: &Order, drives: &Drives, store: &Path) -> Result<Value> {
    let mut paths = vec![
        (IMAGE.to_string(), true),
        (pass(&drives.copy)?, !order.disk),
        (pass(&drives.question)?, true),
        (pass(&drives.answer)?, false),
        (pass(&drives.scratch)?, false),
    ];
    if let Some(runtime) = runtime(order) {
        paths.extend(layers(store, runtime)?.map(|p| (p, true)));
    }
    // The guest sees them in this order, as vda, vdb, ...
    let drives: Vec<Value> = paths
        .iter()
        .enumerate()
        .map(|(i, (path, read_only))| {
            json!({
                "drive_id": format!("d{i}"),
                "path_on_host": path,
                "is_root_device": i == 0,
                "is_read_only": read_only,
            })
        })
        .collect();
    Ok(json!({
        "boot-source": { "kernel_image_path": KERNEL, "boot_args": BOOT_ARGS },
        "drives": drives,
        "machine-config": { "vcpu_count": 1, "mem_size_mib": order.mem_mib },
    }))
}

fn in_memory(bytes: &[u8]) -> Result<OwnedFd> {
    // SAFETY: a static NUL-terminated name; the new descriptor is ours.
    let fd = unsafe {
        let fd = libc::memfd_create(c"vm".as_ptr(), libc::MFD_CLOEXEC);
        ensure!(fd >= 0, "memfd: {}", std::io::Error::last_os_error());
        OwnedFd::from_raw_fd(fd)
    };
    let mut f = File::from(fd);
    f.write_all(bytes)?;
    Ok(f.into())
}

/// No file Firecracker writes may grow past what the keeper made it: the drives are open to
/// it, and a guest that broke out could else fill the keeper's disk.
fn largest(order: &Order, drives: &Drives) -> Result<u64> {
    let len = |fd: &OwnedFd| Ok::<_, std::io::Error>(File::from(fd.try_clone()?).metadata()?.len());
    let own = len(&drives.answer)?.max(len(&drives.scratch)?);
    Ok(match order.disk {
        true => own.max(len(&drives.copy)?),
        false => own,
    })
}

fn limit_files(cmd: &mut Command, len: u64) {
    let limit = libc::rlimit {
        rlim_cur: len,
        rlim_max: len,
    };
    // SAFETY: setrlimit is async-signal-safe, and `limit` is moved into the closure.
    unsafe {
        cmd.pre_exec(move || match libc::setrlimit(libc::RLIMIT_FSIZE, &limit) {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        });
    }
}

fn run(keeper: &UnixStream, order: &Order, drives: &Drives) -> Result<(End, String)> {
    let config = in_memory(&serde_json::to_vec(&vm(order, drives, Path::new(LAYERS))?)?)?;
    let (mut console, out) = std::io::pipe()?;
    let deadline = Instant::now() + Duration::from_secs(order.seconds);
    let mut cmd = Command::new(FIRECRACKER);
    cmd.args(["--level", "Error", "--no-api"])
        .args(["--config-file", &pass(&config)?])
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out);
    limit_files(&mut cmd, largest(order, drives)?);
    let mut child = cmd.spawn().context(FIRECRACKER)?;
    // Ours of the pipe, else it never ends.
    drop(cmd);
    let mut tail = VecDeque::new();
    let cut = watch(keeper, &mut console, &mut tail, deadline);
    if !matches!(cut, Ok(None)) {
        let _ = child.kill();
    }
    let status = reap(&mut child, GOING)?;
    let end = match (cut?, status) {
        (Some(end), _) => end,
        (None, Some(status)) if status.success() => End::Exited,
        (None, Some(status)) => End::Failed(format!("Firecracker ended with {status}")),
        (None, None) => End::Failed("Firecracker closed its console and stayed".into()),
    };
    let console = String::from_utf8_lossy(tail.make_contiguous()).into_owned();
    Ok((end, console))
}

/// Read the console until Firecracker is gone (`None`), keeping only the last of it, or until
/// time is up or the keeper is.
fn watch(
    keeper: &UnixStream,
    console: &mut std::io::PipeReader,
    tail: &mut VecDeque<u8>,
    deadline: Instant,
) -> Result<Option<End>> {
    let mut buf = [0; 16 << 10];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(Some(End::TimedOut));
        }
        let watched = |fd: RawFd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut fds = [watched(console.as_raw_fd()), watched(keeper.as_raw_fd())];
        let ms = left.as_millis().min(60_000) as libc::c_int + 1;
        // SAFETY: two valid pollfds, whose descriptors outlive the call.
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, ms) } < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                return Err(e).context("poll");
            }
            continue;
        }
        // It has nothing more to say: this is it going away.
        if fds[1].revents != 0 {
            return Ok(Some(End::Failed("the keeper hung up".into())));
        }
        if fds[0].revents != 0 {
            let n = console.read(&mut buf)?;
            if n == 0 {
                return Ok(None);
            }
            tail.extend(&buf[..n]);
            tail.drain(..tail.len().saturating_sub(CONSOLE_MAX));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_console_is_read_to_its_end_and_only_its_tail_kept() {
        let (keeper, _other) = UnixStream::pair().unwrap();
        let (mut r, mut w) = std::io::pipe().unwrap();
        let writer = std::thread::spawn(move || {
            for i in 0..5000 {
                writeln!(w, "line {i} of a flood").unwrap();
            }
        });
        let mut tail = VecDeque::new();
        let far = Instant::now() + Duration::from_secs(60);
        assert_eq!(watch(&keeper, &mut r, &mut tail, far).unwrap(), None);
        writer.join().unwrap();
        assert_eq!(tail.len(), CONSOLE_MAX);
        assert!(tail.make_contiguous().ends_with(b"line 4999 of a flood\n"));
    }

    #[test]
    fn a_silent_vm_ends_with_its_time_or_its_keeper() {
        let (keeper, other) = UnixStream::pair().unwrap();
        let (mut r, _w) = std::io::pipe().unwrap();
        let mut tail = VecDeque::new();
        let soon = Instant::now() + Duration::from_millis(50);
        let end = watch(&keeper, &mut r, &mut tail, soon).unwrap();
        assert_eq!(end, Some(End::TimedOut));
        drop(other);
        let far = Instant::now() + Duration::from_secs(60);
        let end = watch(&keeper, &mut r, &mut tail, far).unwrap();
        assert!(matches!(end, Some(End::Failed(_))));
    }

    #[test]
    fn a_vm_that_only_closes_its_console_is_ended() {
        let run = |script: &str, wait| {
            let mut child = Command::new("sh").args(["-c", script]).spawn().unwrap();
            let status = reap(&mut child, wait).unwrap();
            assert!(child.try_wait().unwrap().is_some(), "it is reaped");
            status
        };
        let long = Duration::from_secs(60);
        assert!(run("exit 0", long).unwrap().success());
        assert_eq!(run("exit 3", long).unwrap().code(), Some(3));
        let began = Instant::now();
        assert!(run("exec sleep 600", Duration::from_millis(100)).is_none());
        assert!(began.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn a_drive_cannot_grow() {
        let dir = tempfile::tempdir().unwrap();
        let of = |name: &str, len: u64| {
            let f = File::create(dir.path().join(name)).unwrap();
            f.set_len(len).unwrap();
            OwnedFd::from(f)
        };
        let drives = Drives {
            copy: of("copy", 1 << 20),
            question: of("question", 1 << 20),
            answer: of("answer", 4096),
            scratch: of("scratch", 8192),
        };
        let mut order = Order {
            mem_mib: 1,
            seconds: 1,
            database: false,
            disk: true,
            mail: false,
        };
        assert_eq!(largest(&order, &drives).unwrap(), 1 << 20);
        order.disk = false;
        let max = largest(&order, &drives).unwrap();
        assert_eq!(max, 8192);
        let write = |blocks: u32| {
            let mut cmd = Command::new("dd");
            cmd.args(["if=/dev/zero", "bs=4096", "conv=notrunc"])
                .arg(format!("count={blocks}"))
                .arg(format!("of={}", dir.path().join("scratch").display()));
            limit_files(&mut cmd, max);
            cmd.stderr(Stdio::null()).status().unwrap().success()
        };
        assert!(write(2));
        assert!(!write(3));
        let len = std::fs::metadata(dir.path().join("scratch")).unwrap().len();
        assert_eq!(len, 8192);
    }

    #[test]
    fn only_a_disks_copy_may_be_written() {
        let null = || OwnedFd::from(File::open("/dev/null").unwrap());
        let drives = Drives {
            copy: null(),
            question: null(),
            answer: null(),
            scratch: null(),
        };
        let dir = tempfile::tempdir().unwrap();
        let list =
            json!({"base": {"file": "a.erofs"}, "runtimes": {"stalwart": {"file": "b.erofs"}}});
        std::fs::write(dir.path().join("platform.json"), list.to_string()).unwrap();
        let read_only = |disk, mail| {
            let order = Order {
                mem_mib: 1,
                seconds: 1,
                database: false,
                disk,
                mail,
            };
            let vm = vm(&order, &drives, dir.path()).unwrap();
            let all = vm["drives"].as_array().unwrap().clone();
            all.iter()
                .map(|d| d["is_read_only"].as_bool().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(read_only(false, false), [true, true, true, false, false]);
        assert_eq!(read_only(true, false), [true, false, true, false, false]);
        // Of a mail VM's too, but never the layers.
        assert_eq!(
            read_only(true, true),
            [true, false, true, false, false, true, true]
        );
    }

    #[test]
    fn layers_are_plain_names_beside_their_list() {
        let dir = tempfile::tempdir().unwrap();
        let list = |base: &str, engine: &str| {
            let v = json!({"base": {"file": base}, "runtimes": {"stalwart": {"file": engine}}});
            std::fs::write(dir.path().join("platform.json"), v.to_string()).unwrap();
            layers(dir.path(), "stalwart")
        };
        let got = list("a.erofs", "b.erofs").unwrap();
        assert!(got[0].ends_with("/a.erofs") && got[1].ends_with("/b.erofs"));
        assert!(list("a.erofs", "../b.erofs").is_err());
        assert!(list("/dev/kvm", "b.erofs").is_err());
        std::fs::write(dir.path().join("platform.json"), "{}").unwrap();
        assert!(layers(dir.path(), "stalwart").is_err());
        // A host that has no mail server has the rest.
        let v = json!({"base": {"file": "a.erofs"}, "runtimes": {"rhypedb": {"file": "b.erofs"}}});
        std::fs::write(dir.path().join("platform.json"), v.to_string()).unwrap();
        assert!(layers(dir.path(), "stalwart").is_err());
        assert!(layers(dir.path(), "rhypedb").is_ok());
    }

    #[test]
    fn an_order_names_whose_layers_it_needs() {
        let order = |what: &str| {
            let v = format!(r#"{{"mem_mib":512,"seconds":9,"database":false,{what}}}"#);
            runtime(&serde_json::from_str(&v.replace(",}", "}")).unwrap())
        };
        assert_eq!(order(r#""disk":true,"mail":true"#), Some("stalwart"));
        assert_eq!(order(r#""disk":true"#), None);
        assert_eq!(order(""), None);
    }
}
