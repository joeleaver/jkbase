//! The health check for the data disk (`docs/hung-guest-design.md`) in a real microVM: the musl agent
//! on a real disk, which its own guest then freezes and makes read-only. While it is frozen a server
//! ends, and its next start hangs on its volume.

use super::*;
use jkbase_common::disk_check::DiskAnswer;
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const HOST: &str = "172.23.1.1";
pub(crate) const GUEST: &str = "172.23.1.2";
pub(crate) const TAP: &str = "jkdisk0";
/// What the host allows any health answer.
const AT_ONCE: Duration = Duration::from_secs(1);

/// The server that ends while the disk is frozen.
const ENDS: &str = "ends";

/// An app that does as the test says: one line in, a shell command, its output back.
const APP: &str = r#"#!/bin/busybox sh
export PATH=/bin
read -r line
eval "$line" 2>&1
echo "exit $?"
"#;

async fn ask(port: u16, text: &str) -> std::io::Result<String> {
    let mut s = tokio::net::TcpStream::connect((GUEST, port)).await?;
    s.write_all(text.as_bytes()).await?;
    let mut said = Vec::new();
    s.read_to_end(&mut said).await?;
    Ok(String::from_utf8_lossy(&said).into_owned())
}

/// The whole answer.
async fn told(query: &str) -> serde_json::Value {
    let head = format!("GET /_jkbase/health{query} HTTP/1.0\r\nHost: jkbase\r\n\r\n");
    let said = tokio::time::timeout(AT_ONCE, ask(80, &head)).await;
    let said = said.expect("the health answer hangs").unwrap();
    let (head, body) = said.split_once("\r\n\r\n").unwrap();
    assert!(head.contains(" 200 "), "{said}");
    serde_json::from_str(body).unwrap()
}

/// `None`: an answer that doesn't speak of the disk.
async fn health(query: &str) -> Option<DiskAnswer> {
    let disk = told(query).await.as_object_mut().unwrap().remove("disk")?;
    Some(serde_json::from_value(disk).unwrap())
}

/// Whether the agent says that the server `name` runs.
async fn runs(name: &str) -> bool {
    let told = told("").await;
    let servers = told["servers"].as_array().unwrap();
    let server = servers.iter().find(|s| s["name"] == name).unwrap();
    server["running"].as_bool().unwrap()
}

async fn done(number: u64) -> jkbase_common::disk_check::Finished {
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        let answer = health(&format!("?disk={number}")).await.expect("a disk");
        match answer.last {
            Some(last) if last.number == number => return last,
            _ => assert!(Instant::now() < until, "{answer:?}"),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub(crate) async fn app(command: &str) -> String {
    let line = format!("{command}\n");
    let said = tokio::time::timeout(Duration::from_secs(20), ask(9000, &line)).await;
    let said = said.expect("the app hangs").unwrap();
    println!("[app] {command}: {}", said.trim());
    said
}

pub(crate) async fn app_does(command: &str) {
    let said = app(command).await;
    assert!(said.trim_end().ends_with("exit 0"), "{command}: {said}");
}

/// Of the agent.
async fn threads() -> usize {
    let said = app("ls /proc/1/task | wc -l").await;
    said.lines().next().unwrap().trim().parse().unwrap()
}

///   JKB_DATA with vmlinux.bin, JKB_FC_RELEASE, JKB_AGENT (musl), a static /usr/bin/busybox; as root:
///   tools/onbox-ns.sh <test-bin> --ignored --nocapture the_agent_tells_of_its_disk
#[tokio::test]
#[ignore = "on-box: needs KVM + root + a static busybox + the musl agent + a netns"]
async fn the_agent_tells_of_its_disk() {
    let dir = tempfile::Builder::new()
        .prefix("jkdisk-")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    let disk = dir.join("data.img");
    let image = std::fs::File::create(&disk).unwrap();
    image.set_len(256 << 20).unwrap();
    let quiet = ["-q", "-F", disk.to_str().unwrap()];
    sh("mkfs.ext4", &quiet).await.unwrap();
    let mut vm = boot(dir, "jkdisk", disk, None).await;
    // Its own task, so that the VM is stopped whatever fails.
    let looked = tokio::spawn(look()).await;
    vm.stop().await.unwrap();
    looked.unwrap();
}

/// A VM on `disk` with the test's app. Its files are in `dir`.
pub(crate) async fn boot(
    dir: &Path,
    id: &str,
    disk: PathBuf,
    cgroup: Option<PathBuf>,
) -> jkbase_orch::vm::VmInstance {
    use jkbase_orch::vm::{VmConfig, VmInstance};
    use std::os::unix::fs::PermissionsExt;

    let var = |name: &str| PathBuf::from(std::env::var(name).expect(name));
    let (data, release, agent) = (var("JKB_DATA"), var("JKB_FC_RELEASE"), var("JKB_AGENT"));
    let program = |from: &Path, to: PathBuf| {
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(from, &to).unwrap();
        std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o755)).unwrap();
    };

    // The deployment: an app and the server that is to end, each with the volume and a root of its own.
    let staged = dir.join("staged");
    std::fs::write(dir.join("answer"), APP).unwrap();
    for (name, port) in [("app", 9000), (ENDS, 9001)] {
        let root = staged.join("_servers").join(name);
        program(Path::new("/usr/bin/busybox"), root.join("bin/busybox"));
        program(&dir.join("answer"), root.join("answer"));
        for d in ["data", "proc", "tmp"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let start = format!(
            "B=/bin/busybox; $B mount -t proc proc /proc; $B mount -t tmpfs tmp /tmp; \
             echo $$ >> /data/{name}.pids; exec $B nc -ll -p {port} -e /answer"
        );
        let manifest = serde_json::json!({
            "port": port,
            "cmd": ["/bin/busybox", "sh", "-c", start],
            "env": {},
            "volumes": [{"name": "data", "mount": "/data"}],
        });
        let file = staged.join(format!("_servers/{name}.json"));
        std::fs::write(file, manifest.to_string()).unwrap();
    }
    let plan = crate::layer_plan::compute_layer_plan(&staged, &data, true, true).unwrap();
    let meta = dir.join("meta.ext4");
    let none = Default::default();
    crate::layer_plan::build_metadata_image(
        &staged,
        &plan,
        &none,
        &Default::default(),
        None,
        None,
        None,
        &meta,
    )
    .unwrap();

    let stage = dir.join("vda");
    for d in ["proc", "sys", "dev", "tmp", "run", "srv/www", "mnt/data"] {
        std::fs::create_dir_all(stage.join(d)).unwrap();
    }
    program(&agent, stage.join("sbin/init"));
    let rootfs = dir.join("vda.ext4");
    let io = jkbase_orch::host_io::IoClass::unplaced_build();
    jkbase_orch::build_image::build_ro_ext4_from_dir(&stage, &rootfs, 48, io).unwrap();

    let tap = TAP;
    sh("ip", &["tuntap", "add", "dev", tap, "mode", "tap"])
        .await
        .unwrap();
    sh("ip", &["addr", "add", &format!("{HOST}/24"), "dev", tap])
        .await
        .unwrap();
    sh("ip", &["link", "set", tap, "up"]).await.unwrap();
    let config = VmConfig {
        firecracker_bin: release.join("firecracker-v1.15.1-x86_64"),
        kernel_path: fixture_kernel(&data),
        rootfs_path: rootfs,
        metadata_image_path: Some(meta),
        layer_paths: plan.layer_paths.clone(),
        data_disk_path: Some(disk),
        vcpu_count: 1,
        mem_size_mib: 256,
        tap_device: Some(tap.into()),
        guest_mac: Some("AA:FC:00:00:23:12".into()),
        guest_ip: Some(GUEST.into()),
        gateway_ip: Some(HOST.into()),
        vsock_cid: None,
        runtime_cgroup_parent: cgroup,
    };
    VmInstance::start(id, &config, &dir.join("run"))
        .await
        .unwrap()
}

/// Until the app answers.
pub(crate) async fn up() {
    let until = Instant::now() + Duration::from_secs(45);
    for port in [9000, 9001] {
        while ask(port, "true\n").await.is_err() {
            assert!(Instant::now() < until, "the VM doesn't come up");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

async fn look() {
    up().await;
    // Unasked nothing is made; asked, the block is on the disk. Its root is mounted once more to see.
    app_does("mkdir /tmp/root; set -- $(grep 'vdc$' /proc/partitions); mknod /tmp/vdc b $1 $2")
        .await;
    app_does("mount -t ext4 /tmp/vdc /tmp/root").await;
    assert_eq!(health("").await, None);
    app_does("test ! -e /tmp/root/.jkbase-disk-check").await;
    let last = done(7).await;
    println!("the first took {} ms", last.took_ms);
    assert_eq!(last.error, None);
    app_does("grep -q '^7$' /tmp/root/.jkbase-disk-check").await;

    // From inside: refused, and the number stays.
    for ip in ["127.0.0.1", GUEST] {
        let said = app(&format!("wget -O - http://{ip}/_jkbase/health?disk=99")).await;
        assert!(said.contains("404"), "{ip}: {said}");
    }
    assert_eq!(done(7).await, last);

    // Frozen: each answer comes at once, the wait grows, and one thread is added: that of the start,
    // which hangs. The agent looks for ended servers every 5 s, so it does for most of the 20 s.
    let pids = app("cat /data/ends.pids").await;
    let pid = pids.lines().next().unwrap().to_string();
    app_does("fsfreeze -f /data").await;
    let open = health("?disk=8").await.unwrap().open.expect("it is open");
    assert_eq!(open.number, 8);
    let before = threads().await;
    assert!(runs(ENDS).await);
    app_does(&format!("kill -9 {pid}")).await;
    let mut waited = open.waited_ms;
    for number in 0..40 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let answer = health(&format!("?disk={}", 100 + number)).await.unwrap();
        assert_eq!(answer.last, Some(last.clone()));
        let open = answer.open.expect("still open");
        assert!(open.number == 8 && open.waited_ms > waited, "{open:?}");
        waited = open.waited_ms;
        assert_eq!(health("").await, None);
    }
    assert!(!runs(ENDS).await && runs("app").await);
    // Others may have ended meanwhile.
    assert!(threads().await <= before + 1);
    app_does("fsfreeze -u /data").await;
    let thawed = done(8).await;
    assert!(
        thawed.error.is_none() && thawed.took_ms >= waited,
        "{thawed:?}"
    );
    let until = Instant::now() + Duration::from_secs(20);
    while !runs(ENDS).await || ask(9001, "true\n").await.is_err() {
        assert!(
            Instant::now() < until,
            "the server that ended isn't started"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // Started once, not once for each look.
    let pids = app("cat /data/ends.pids").await;
    assert_eq!(
        pids.lines().count(),
        3,
        "two starts and the exit code: {pids}"
    );

    app_does("mount -o remount,ro /tmp/root").await;
    let error = done(9).await.error.expect("read-only");
    assert!(error.contains("Read-only file system"), "{error}");
    app_does("mount -o remount,rw /tmp/root").await;
    assert_eq!(done(10).await.error, None);
}
