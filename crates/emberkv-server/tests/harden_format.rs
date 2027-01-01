//! Review of T-8.4: what `format` refuses, and a store whose index is larger
//! than the records of its SSD. Real files and the real binary. A server is
//! only ever stopped through the `Child` handle the test got.

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use emberkv_client::{Class, Client};
use emberkv_core::consts::SB_SIZE;
use emberkv_core::superblock::pick_superblock_in_place;
use emberkv_proto::Status;

const SERVER: &str = env!("CARGO_BIN_EXE_emberkv-server");
const WAIT: Duration = Duration::from_secs(30);

static SPAWN: Mutex<()> = Mutex::new(());

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("harden-format-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        Self(dir)
    }

    /// Every file of the directory, by name.
    fn files(&self) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files: Vec<_> = fs::read_dir(&self.0)
            .expect("read_dir")
            .map(|e| e.expect("entry").path())
            .map(|p| (p.clone(), fs::read(&p).expect("read")))
            .collect();
        files.sort();
        files
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn format(dir: &Path, shards: &str, shard_gb: &str, max_keys: &str, extra: &[&str]) -> Output {
    let _lock = SPAWN.lock().unwrap_or_else(PoisonError::into_inner);
    Command::new(SERVER)
        .args(["format", "--shards", shards, "--shard-gb", shard_gb])
        .args(["--max-keys", max_keys, "--dir"])
        .arg(dir)
        .args(extra)
        .output()
        .expect("format")
}

fn assert_ok(out: &Output) {
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
}

struct Server {
    child: Child,
    port: u16,
}

impl Server {
    fn start(dir: &Path) -> Server {
        let lock = SPAWN.lock().unwrap_or_else(PoisonError::into_inner);
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("a free port")
            .port();
        let child = Command::new(SERVER)
            .args(["run", "--ram-gb", "0.0625", "--allow-buffered", "--port"])
            .arg(port.to_string())
            .arg("--dir")
            .arg(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn");
        drop(lock);
        let mut server = Server { child, port };
        let deadline = Instant::now() + WAIT;
        loop {
            let status = server.child.try_wait().expect("try_wait");
            assert_eq!(status, None, "the server stopped while starting");
            if Client::connect("127.0.0.1", port).is_ok_and(|mut c| c.stats(0).is_ok()) {
                return server;
            }
            assert!(Instant::now() < deadline, "the server hung while starting");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn client(&self) -> Client {
        Client::connect("127.0.0.1", self.port).expect("connect")
    }

    /// A clean stop, which writes a checkpoint.
    fn stop(mut self) {
        let status = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .expect("kill");
        assert!(status.success());
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                assert_eq!(status.code(), Some(0));
                return;
            }
            assert!(Instant::now() < deadline, "the server hung on SIGTERM");
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Repeats `ask` while the shard still opens its store: the server answers
/// STATS before every shard is ready.
fn when_ready<T>(mut ask: impl FnMut() -> Result<T, Status>) -> Result<T, Status> {
    let deadline = Instant::now() + WAIT;
    loop {
        match ask() {
            Err(Status::ErrNotReady) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            done => return done,
        }
    }
}

fn put(server: &Server, class: Class, key: &[u8], value: &[u8]) {
    let done = when_ready(|| server.client().put(class, key, value, 0).expect("put"));
    assert_eq!(done, Ok(()));
}

fn get(server: &Server, class: Class, key: &[u8]) -> Option<Vec<u8>> {
    when_ready(|| server.client().get(class, key).expect("get io")).expect("get")
}

#[test]
fn a_refused_format_force_leaves_the_store_as_it_was() {
    let dir = TempDir::new("force");
    assert_ok(&format(&dir.0, "2", "0.0234375", "1000", &[]));
    let server = Server::start(&dir.0);
    for i in 0..32u32 {
        put(&server, Class::Durable, &i.to_le_bytes(), b"kept");
    }
    server.stop();
    let before = dir.files();

    // One segment can index 113,792 keys.
    let out = format(&dir.0, "2", "0.001", "200000", &["--force"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(err.contains("--max-keys 200000"), "{err}");
    assert!(dir.files() == before, "a file changed or went away");

    let server = Server::start(&dir.0);
    for i in 0..32u32 {
        let got = get(&server, Class::Durable, &i.to_le_bytes());
        assert_eq!(got.as_deref(), Some(b"kept".as_slice()));
    }
    server.stop();

    // A directory that does not exist is not made either.
    let absent = dir.0.join("absent");
    assert!(!format(&absent, "1", "0.001", "200000", &[])
        .status
        .success());
    assert!(!absent.exists());
}

#[test]
fn a_small_ssd_sized_for_many_ram_keys_opens_again_after_a_checkpoint() {
    let dir = TempDir::new("ram-keys");
    // 250,000 buckets: more than the 40-byte records of 64 segments fill.
    assert_ok(&format(&dir.0, "1", "0.0625", "1750000", &[]));
    let server = Server::start(&dir.0);
    put(&server, Class::Durable, b"d", b"durable");
    put(&server, Class::Cache, b"c", b"cache");
    server.stop();

    let bytes = fs::read(dir.0.join("shard-000.dat")).expect("read");
    let copy = SB_SIZE as usize;
    let sb = pick_superblock_in_place(&bytes[..copy], &bytes[copy..2 * copy]).expect("valid");
    assert!(
        sb.ckpt_first_seg.is_some() && sb.clean,
        "no checkpoint: {sb:?}"
    );
    drop(bytes);

    for _ in 0..2 {
        let server = Server::start(&dir.0);
        let got = get(&server, Class::Durable, b"d");
        assert_eq!(got.as_deref(), Some(b"durable".as_slice()));
        server.stop();
    }
}
