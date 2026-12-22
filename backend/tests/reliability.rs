//! Reliability tests: GPUShift must never report success for a worker it
//! could not use, and must say why.
//!
//! Each test runs the real `gpushift` binary as a subprocess and checks three
//! things: the exit code, the diagnostics on stderr, and how long it took.
//!
//! Scenarios that need a live SSH server start a private, throwaway `sshd` on
//! 127.0.0.1 (no root, no system config touched). If `sshd` is not installed
//! those tests are skipped, unless GPUSHIFT_REQUIRE_SSHD=1 (set in CI), in
//! which case they fail.

use std::{
    fs,
    io::Write,
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

const BIN: &str = env!("CARGO_BIN_EXE_gpushift");

// Exit-code contract (mirrors src/main.rs).
const EXIT_OK: i32 = 0;
const EXIT_USAGE: i32 = 1;
const EXIT_UNREACHABLE: i32 = 2;
const EXIT_REMOTE_FAILED: i32 = 3;
const EXIT_REJECTED: i32 = 4;

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("gpushift-test-{}-{tag}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
    elapsed: Duration,
}

impl Run {
    fn show(&self) -> String {
        format!(
            "exit={} elapsed={:.2}s\n--- stdout ---\n{}--- stderr ---\n{}",
            self.code,
            self.elapsed.as_secs_f64(),
            self.stdout,
            self.stderr
        )
    }
    /// A failure must never print a success verdict line.
    fn assert_no_success_line(&self) {
        assert!(
            !self.stdout.lines().any(|l| l.starts_with("REACHABLE")),
            "failure printed a success verdict\n{}",
            self.show()
        );
    }
    fn assert_stderr_has(&self, needles: &[&str]) {
        for n in needles {
            assert!(
                self.stderr.contains(n),
                "stderr missing {n:?}\n{}",
                self.show()
            );
        }
    }
}

/// Write a one-profile TSV and run `gpushift <args>` against it.
fn gpushift(profile_line: &str, args: &[&str], envs: &[(&str, &str)]) -> Run {
    let dir = temp_dir("cfg");
    let cfg = dir.join("profiles.tsv");
    fs::write(&cfg, format!("{profile_line}\n")).unwrap();
    let mut cmd = Command::new(BIN);
    cmd.args(args)
        .env("GPUSHIFT_PROFILES", &cfg)
        .env_remove("GPUSHIFT_CONNECT_TIMEOUT")
        .env_remove("GPUSHIFT_KNOWN_HOSTS")
        .stdin(Stdio::null());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let started = Instant::now();
    let out = cmd.output().expect("run gpushift");
    Run {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into(),
        stderr: String::from_utf8_lossy(&out.stderr).into(),
        elapsed: started.elapsed(),
    }
}

fn profile(id: &str, host: &str, port: u16, user: &str, key: &str) -> String {
    format!("{id}\tNVIDIA\tTest worker\t{host}\t{port}\t{user}\t{key}\t-")
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn current_user() -> String {
    let out = Command::new("id").arg("-un").output().expect("id -un");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn find_sshd() -> Option<PathBuf> {
    [
        "/usr/sbin/sshd",
        "/usr/local/sbin/sshd",
        "/opt/homebrew/sbin/sshd",
    ]
    .iter()
    .map(PathBuf::from)
    .find(|p| p.is_file())
}

/// Returns None (and the test returns early) when sshd is unavailable,
/// unless GPUSHIFT_REQUIRE_SSHD=1.
macro_rules! need_sshd {
    ($opts:expr) => {
        match Sshd::start($opts) {
            Some(s) => s,
            None => {
                if std::env::var("GPUSHIFT_REQUIRE_SSHD").as_deref() == Ok("1") {
                    panic!("sshd required (GPUSHIFT_REQUIRE_SSHD=1) but not available");
                }
                eprintln!("SKIPPED: sshd not installed");
                return;
            }
        }
    };
}

fn find_sftp_server() -> Option<PathBuf> {
    [
        "/usr/lib/openssh/sftp-server",
        "/usr/libexec/openssh/sftp-server",
        "/usr/libexec/sftp-server",
    ]
    .iter()
    .map(PathBuf::from)
    .find(|p| p.is_file())
}

fn keygen(path: &Path) {
    let ok = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(path)
        .status()
        .expect("ssh-keygen")
        .success();
    assert!(ok, "ssh-keygen failed");
}

/// A private sshd on 127.0.0.1 that trusts one generated client key.
struct Sshd {
    child: Child,
    dir: PathBuf,
    port: u16,
    client_key: PathBuf,
    known_hosts: PathBuf,
}

impl Sshd {
    /// `force_command`: run this on the worker instead of whatever the client
    /// asked for. Used to simulate a worker that dies or freezes mid-job.
    fn start(force_command: Option<&str>) -> Option<Sshd> {
        let sshd = find_sshd()?;
        let dir = temp_dir("sshd");
        let host_key = dir.join("host_key");
        let client_key = dir.join("client_key");
        keygen(&host_key);
        keygen(&client_key);
        fs::copy(dir.join("client_key.pub"), dir.join("authorized_keys")).unwrap();
        // Privilege-separation directory; only needed (and only possible) as root.
        let _ = fs::create_dir_all("/run/sshd");

        let port = free_port();
        let mut cfg = format!(
            "Port {port}\nListenAddress 127.0.0.1\nHostKey {hk}\nAuthorizedKeysFile {ak}\n\
             PidFile {pid}\nPubkeyAuthentication yes\nPasswordAuthentication no\n\
             KbdInteractiveAuthentication no\nUsePAM no\nStrictModes no\n\
             PermitRootLogin prohibit-password\nLogLevel ERROR\n",
            hk = host_key.display(),
            ak = dir.join("authorized_keys").display(),
            pid = dir.join("sshd.pid").display(),
        );
        // scp uses the SFTP subsystem by default (OpenSSH 9+).
        if let Some(sftp) = find_sftp_server() {
            cfg.push_str(&format!("Subsystem sftp {}\n", sftp.display()));
        }
        if let Some(fc) = force_command {
            cfg.push_str(&format!("ForceCommand {fc}\n"));
        }
        let cfg_path = dir.join("sshd_config");
        fs::write(&cfg_path, cfg).unwrap();

        let host_pub = fs::read_to_string(dir.join("host_key.pub")).unwrap();
        let known_hosts = dir.join("known_hosts");
        fs::write(&known_hosts, format!("[127.0.0.1]:{port} {host_pub}")).unwrap();

        let child = Command::new(sshd)
            .args(["-D", "-e", "-f"])
            .arg(&cfg_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let s = Sshd {
            child,
            dir,
            port,
            client_key,
            known_hosts,
        };
        // Wait until it accepts connections.
        let deadline = Instant::now() + Duration::from_secs(10);
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(
                Instant::now() < deadline,
                "sshd did not start on port {port}"
            );
            thread::sleep(Duration::from_millis(50));
        }
        Some(s)
    }
    fn profile(&self) -> String {
        profile(
            "worker",
            "127.0.0.1",
            self.port,
            &current_user(),
            &self.client_key.display().to_string(),
        )
    }
    fn env(&self) -> Vec<(&'static str, String)> {
        vec![(
            "GPUSHIFT_KNOWN_HOSTS",
            self.known_hosts.display().to_string(),
        )]
    }
    fn run(&self, args: &[&str], extra: &[(&str, &str)]) -> Run {
        let env = self.env();
        let mut all: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        all.extend_from_slice(extra);
        gpushift(&self.profile(), args, &all)
    }
}

impl Drop for Sshd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

// ---------------------------------------------------------------------------
// Control: a healthy worker must succeed, or the failure tests prove nothing.
// ---------------------------------------------------------------------------

#[test]
fn healthy_worker_status_succeeds() {
    let sshd = need_sshd!(None);
    let r = sshd.run(&["status", "worker"], &[]);
    assert_eq!(r.code, EXIT_OK, "{}", r.show());
    assert_eq!(r.stdout.trim(), "REACHABLE\tworker", "{}", r.show());
}

// ---------------------------------------------------------------------------
// Unreachable worker: exit 2, UNREACHABLE verdict, diagnostics, bounded time.
// ---------------------------------------------------------------------------

#[test]
fn connection_refused_fails_fast_with_exit_2() {
    // Bind then release a port so nothing is listening on it.
    let port = free_port();
    let r = gpushift(
        &profile("dead", "127.0.0.1", port, "tester", "-"),
        &["status", "dead"],
        &[],
    );
    assert_eq!(r.code, EXIT_UNREACHABLE, "{}", r.show());
    assert_eq!(r.stdout.trim(), "UNREACHABLE\tdead", "{}", r.show());
    r.assert_no_success_line();
    r.assert_stderr_has(&[
        "worker unreachable (connection refused)",
        "profile:  dead",
        &format!("target:   tester@127.0.0.1:{port}"),
        "timeout:  10s",
        "elapsed:",
        "hint:",
    ]);
    assert!(
        r.elapsed < Duration::from_secs(5),
        "refused should fail fast\n{}",
        r.show()
    );
}

#[test]
fn unroutable_host_times_out_within_limit() {
    // 192.0.2.0/24 is TEST-NET-1 (RFC 5737): reserved, never routed. Depending
    // on the network it either times out or is refused locally; both are exit 2.
    let r = gpushift(
        &profile("void", "192.0.2.1", 22, "tester", "-"),
        &["status", "void"],
        &[("GPUSHIFT_CONNECT_TIMEOUT", "2")],
    );
    assert_eq!(r.code, EXIT_UNREACHABLE, "{}", r.show());
    r.assert_no_success_line();
    r.assert_stderr_has(&[
        "worker unreachable",
        "target:   tester@192.0.2.1:22",
        "timeout:  2s",
    ]);
    assert!(
        r.elapsed < Duration::from_secs(8),
        "must respect the 2s timeout\n{}",
        r.show()
    );
}

#[test]
fn unresolvable_host_name_exits_2() {
    // .invalid is reserved and guaranteed never to resolve (RFC 2606).
    let r = gpushift(
        &profile("typo", "gpu.gpushift-test.invalid", 22, "tester", "-"),
        &["status", "typo"],
        &[],
    );
    assert_eq!(r.code, EXIT_UNREACHABLE, "{}", r.show());
    r.assert_no_success_line();
    r.assert_stderr_has(&["host name did not resolve", "Check the host field"]);
}

#[test]
fn silent_worker_times_out_instead_of_hanging() {
    // Accepts TCP but never sends an SSH banner: a booting or wedged instance.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        let mut held = Vec::new();
        for s in listener.incoming().flatten() {
            held.push(s); // keep the socket open, say nothing
        }
    });
    let r = gpushift(
        &profile("mute", "127.0.0.1", port, "tester", "-"),
        &["status", "mute"],
        &[("GPUSHIFT_CONNECT_TIMEOUT", "2")],
    );
    assert_eq!(r.code, EXIT_UNREACHABLE, "{}", r.show());
    r.assert_no_success_line();
    r.assert_stderr_has(&["no SSH response from worker", "timeout:  2s"]);
    assert!(
        r.elapsed >= Duration::from_millis(1500) && r.elapsed < Duration::from_secs(8),
        "should wait about the timeout, then stop\n{}",
        r.show()
    );
}

#[test]
fn worker_that_drops_during_handshake_exits_2() {
    // Sends an SSH banner, then slams the connection shut.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for mut s in listener.incoming().flatten() {
            let _ = s.write_all(b"SSH-2.0-FlakyWorker\r\n");
            thread::sleep(Duration::from_millis(100));
            drop(s);
        }
    });
    let r = gpushift(
        &profile("flaky", "127.0.0.1", port, "tester", "-"),
        &["probe", "flaky"],
        &[],
    );
    assert_eq!(r.code, EXIT_UNREACHABLE, "{}", r.show());
    r.assert_stderr_has(&["worker unreachable", "target:   tester@127.0.0.1"]);
}

// ---------------------------------------------------------------------------
// Worker dies or freezes mid-job: partial output must not count as success.
// ---------------------------------------------------------------------------

#[test]
fn worker_killed_mid_job_exits_2_and_flags_incomplete() {
    // The worker prints some output, then its SSH session is killed,
    // like a preempted spot instance or an OOM kill.
    let sshd = need_sshd!(Some(
        "sh -c 'echo partial-gpu-output; sleep 1; kill -9 $PPID'"
    ));
    let r = sshd.run(&["probe", "worker"], &[]);
    assert_eq!(r.code, EXIT_UNREACHABLE, "{}", r.show());
    assert!(
        r.stdout.contains("partial-gpu-output"),
        "live output should still be shown\n{}",
        r.show()
    );
    r.assert_stderr_has(&["connection lost", "may be incomplete"]);
}

#[test]
fn worker_frozen_mid_job_is_detected_by_keepalive() {
    // The worker's session freezes (SIGSTOP) with TCP still open. Without
    // keepalives ssh would wait forever; with them it gives up in ~15s.
    let pid_file = temp_dir("freeze").join("session.pid");
    let sshd = need_sshd!(Some(&format!(
        "sh -c 'echo $PPID > {}; echo started; kill -STOP $PPID'",
        pid_file.display()
    )));
    let r = sshd.run(&["probe", "worker"], &[]);
    // Unfreeze-and-kill the stopped session so it does not linger.
    if let Ok(pid) = fs::read_to_string(&pid_file) {
        let _ = Command::new("kill").args(["-9", pid.trim()]).status();
    }
    assert_eq!(r.code, EXIT_UNREACHABLE, "{}", r.show());
    r.assert_stderr_has(&[
        "connection lost (worker stopped responding)",
        "may be incomplete",
    ]);
    assert!(
        r.elapsed < Duration::from_secs(40),
        "keepalive should end the wait\n{}",
        r.show()
    );
}

// ---------------------------------------------------------------------------
// Worker reachable but refuses us: exit 4, REJECTED.
// ---------------------------------------------------------------------------

#[test]
fn wrong_key_is_rejected_with_exit_4() {
    let sshd = need_sshd!(None);
    let stranger = sshd.dir.join("stranger_key");
    keygen(&stranger);
    let line = profile(
        "worker",
        "127.0.0.1",
        sshd.port,
        &current_user(),
        &stranger.display().to_string(),
    );
    let kh = sshd.known_hosts.display().to_string();
    let r = gpushift(
        &line,
        &["status", "worker"],
        &[("GPUSHIFT_KNOWN_HOSTS", &kh)],
    );
    assert_eq!(r.code, EXIT_REJECTED, "{}", r.show());
    assert_eq!(r.stdout.trim(), "REJECTED\tworker", "{}", r.show());
    r.assert_stderr_has(&[
        "worker rejected connection (authentication failed)",
        "authorized_keys",
    ]);
}

#[test]
fn changed_host_key_is_rejected_with_exit_4() {
    let sshd = need_sshd!(None);
    // Trust a different host key than the one the server presents.
    let other = sshd.dir.join("other_host_key");
    keygen(&other);
    let other_pub = fs::read_to_string(other.with_extension("pub")).unwrap();
    let kh = sshd.dir.join("wrong_known_hosts");
    fs::write(&kh, format!("[127.0.0.1]:{} {other_pub}", sshd.port)).unwrap();
    let r = gpushift(
        &sshd.profile(),
        &["status", "worker"],
        &[("GPUSHIFT_KNOWN_HOSTS", &kh.display().to_string())],
    );
    assert_eq!(r.code, EXIT_REJECTED, "{}", r.show());
    r.assert_no_success_line();
    r.assert_stderr_has(&["host key not trusted", "Never disable host-key checking"]);
}

// ---------------------------------------------------------------------------
// Worker reachable, command fails: exit 3 (distinct from unreachable).
// ---------------------------------------------------------------------------

#[test]
fn render_upload_dropped_mid_transfer_exits_2_without_claiming_success() {
    // The worker's file-transfer server crashes partway through the .blend
    // upload, like an instance preempted or out of disk during a transfer.
    let Some(sftp) = find_sftp_server() else {
        if std::env::var("GPUSHIFT_REQUIRE_SSHD").as_deref() == Ok("1") {
            panic!("sftp-server required (GPUSHIFT_REQUIRE_SSHD=1) but not found");
        }
        eprintln!("SKIPPED: sftp-server not installed");
        return;
    };
    let scripts = temp_dir("transfer");
    let worker = scripts.join("worker.sh");
    let marker = scripts.join("crashed");
    // GPUShift creates a per-job directory with `mkdir -p <job>/output`.
    // The test worker is this machine, so the script records that directory.
    let job_file = scripts.join("job_dir");
    // Setup commands run normally. For the transfer, a watchdog kills the
    // real SFTP server once 1 MiB of the upload has arrived (or after 10s).
    fs::write(
        &worker,
        format!(
            "#!/bin/sh\n\
             case \"$SSH_ORIGINAL_COMMAND\" in\n\
               mkdir*)\n\
                 d=${{SSH_ORIGINAL_COMMAND#mkdir -p }}; echo \"${{d%/output}}\" > {job}\n\
                 exec sh -c \"$SSH_ORIGINAL_COMMAND\" ;;\n\
             esac\n\
             input=\"$(cat {job})/input.blend\"\n\
             (\n\
               i=0\n\
               while [ \"$(wc -c < \"$input\" 2>/dev/null || echo 0)\" -lt 1048576 ] && [ $i -lt 1000 ]; do\n\
                 sleep 0.01; i=$((i+1))\n\
               done\n\
               touch {marker}; kill -9 $$\n\
             ) &\n\
             exec {sftp}\n",
            job = job_file.display(),
            marker = marker.display(),
            sftp = sftp.display(),
        ),
    )
    .unwrap();
    let sshd = need_sshd!(Some(&format!("/bin/sh {}", worker.display())));

    // A 64 MiB scene file, so the crash lands well inside the transfer.
    let blend = scripts.join("scene.blend");
    fs::write(&blend, vec![0u8; 64 * 1024 * 1024]).unwrap();
    let out_dir = scripts.join("renders");
    let blend_s = blend.display().to_string();
    let out_s = out_dir.display().to_string();

    let r = sshd.run(&["render", "worker", &blend_s, "1", &out_s], &[]);
    let job_dir = fs::read_to_string(&job_file)
        .unwrap_or_default()
        .trim()
        .to_string();
    assert!(
        job_dir.starts_with("/tmp/gpushift/jobs/"),
        "unexpected job dir {job_dir:?}\n{}",
        r.show()
    );
    let uploaded = fs::metadata(format!("{job_dir}/input.blend"))
        .map(|m| m.len())
        .unwrap_or(0);
    let _ = fs::remove_dir_all(&job_dir);

    assert!(
        marker.exists(),
        "the crash should happen during the transfer\n{}",
        r.show()
    );
    assert!(
        uploaded < 64 * 1024 * 1024,
        "upload should be partial, got {uploaded} bytes\n{}",
        r.show()
    );
    assert_eq!(r.code, EXIT_UNREACHABLE, "{}", r.show());
    assert!(
        !r.stdout.contains("Render transferred"),
        "must not report a finished render\n{}",
        r.show()
    );
    r.assert_stderr_has(&["connection lost", "may be incomplete", "scp:"]);
    let frames = fs::read_dir(&out_dir).map(|d| d.count()).unwrap_or(0);
    assert_eq!(frames, 0, "no output should be downloaded\n{}", r.show());
}

#[test]
fn failing_remote_command_exits_3_not_2() {
    // The test worker has no GPU tools, so the probe command itself fails.
    let sshd = need_sshd!(Some(
        "sh -c 'echo nvidia-smi: command not found >&2; exit 127'"
    ));
    let r = sshd.run(&["probe", "worker"], &[]);
    assert_eq!(r.code, EXIT_REMOTE_FAILED, "{}", r.show());
    r.assert_stderr_has(&["remote command failed (exit 127)", "The worker was reached"]);
}

// ---------------------------------------------------------------------------
// Usage errors: exit 1, before any network activity.
// ---------------------------------------------------------------------------

#[test]
fn invalid_timeout_is_a_usage_error() {
    let r = gpushift(
        &profile("w", "127.0.0.1", 22, "tester", "-"),
        &["status", "w"],
        &[("GPUSHIFT_CONNECT_TIMEOUT", "forever")],
    );
    assert_eq!(r.code, EXIT_USAGE, "{}", r.show());
    r.assert_stderr_has(&["GPUSHIFT_CONNECT_TIMEOUT"]);
    assert!(r.stdout.is_empty(), "{}", r.show());
}

#[test]
fn unknown_profile_is_a_usage_error() {
    let r = gpushift(
        &profile("w", "127.0.0.1", 22, "tester", "-"),
        &["status", "nope"],
        &[],
    );
    assert_eq!(r.code, EXIT_USAGE, "{}", r.show());
    r.assert_stderr_has(&["Unknown profile: nope"]);
}
