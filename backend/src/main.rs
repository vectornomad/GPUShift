//! GPUShift v0.1: provider-neutral SSH GPU workload router.
//! No third party crates. Does not pretend remote GPUs are native Metal devices.
use std::{
    env, fs,
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Command, Stdio},
    time::Instant,
};

// ---------------------------------------------------------------------------
// Exit-code contract (see docs/RELIABILITY.md). Automation depends on these
// values, so they must never change meaning.
// ---------------------------------------------------------------------------
const EXIT_OK: i32 = 0;
/// Bad arguments, bad config, unknown profile, local tool missing.
const EXIT_USAGE: i32 = 1;
/// Worker could not be reached, or the connection dropped mid-job.
const EXIT_UNREACHABLE: i32 = 2;
/// Worker was reached, but the remote command (or transfer) failed.
const EXIT_REMOTE_FAILED: i32 = 3;
/// Worker answered, but SSH refused us (authentication or host key).
const EXIT_REJECTED: i32 = 4;

const DEFAULT_CONNECT_TIMEOUT: u64 = 10;

/// A failure with the process exit code it maps to.
#[derive(Debug)]
struct Fail {
    code: i32,
    message: String,
}
impl From<String> for Fail {
    fn from(message: String) -> Self {
        Fail {
            code: EXIT_USAGE,
            message,
        }
    }
}
impl From<&str> for Fail {
    fn from(message: &str) -> Self {
        Fail {
            code: EXIT_USAGE,
            message: message.into(),
        }
    }
}

#[derive(Clone, Debug)]
struct Profile {
    id: String,
    vendor: String,
    label: String,
    host: String,
    port: u16,
    user: String,
    identity: String,
    stream_host: String,
}

fn valid_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 255
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-._:@".contains(c))
}
fn valid_path(s: &str) -> bool {
    !s.is_empty() && !s.contains('\n') && !s.contains('\r') && !s.contains('\0')
}
fn config_path() -> PathBuf {
    if let Ok(v) = env::var("GPUSHIFT_PROFILES") {
        return PathBuf::from(v);
    }
    let home = env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".config/gpushift/profiles.tsv")
}
fn load() -> Result<Vec<Profile>, String> {
    let path = config_path();
    let data =
        fs::read_to_string(&path).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    parse_profiles(&data)
}
fn parse_profiles(data: &str) -> Result<Vec<Profile>, String> {
    let mut profiles = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (i, line) in data.lines().enumerate() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let x: Vec<&str> = line.split('\t').collect();
        if x.len() != 8 {
            return Err(format!(
                "Line {}: expected eight TAB-separated fields",
                i + 1
            ));
        }
        if x[0].starts_with('-') {
            return Err(format!("Line {}: invalid profile ID", i + 1));
        }
        let port = x[4]
            .parse::<u16>()
            .map_err(|_| format!("Line {}: invalid port", i + 1))?;
        if port == 0
            || !valid_token(x[0])
            || !valid_token(x[1])
            || !valid_token(x[3])
            || x[3].starts_with('-')
            || !valid_token(x[5])
            || x[5].starts_with('-')
            || !valid_path(x[6])
            || x[6].starts_with('-') && x[6] != "-"
            || (!x[7].is_empty() && !valid_token(x[7]))
        {
            return Err(format!("Line {}: invalid profile field", i + 1));
        }
        if !["NVIDIA", "AMD", "Intel"].contains(&x[1]) {
            return Err(format!(
                "Line {}: vendor must be NVIDIA, AMD or Intel",
                i + 1
            ));
        }
        if !seen.insert(x[0].to_string()) {
            return Err(format!("Line {}: duplicate profile ID {}", i + 1, x[0]));
        }
        profiles.push(Profile {
            id: x[0].into(),
            vendor: x[1].into(),
            label: x[2].into(),
            host: x[3].into(),
            port,
            user: x[5].into(),
            identity: x[6].into(),
            stream_host: x[7].into(),
        });
    }
    if profiles.is_empty() {
        return Err("No profiles configured".into());
    }
    Ok(profiles)
}
fn selected<'a>(p: &'a [Profile], id: &str) -> Result<&'a Profile, String> {
    p.iter()
        .find(|x| x.id == id)
        .ok_or_else(|| format!("Unknown profile: {id}"))
}
/// Seconds SSH may spend connecting and exchanging banners before giving up.
/// Override with GPUSHIFT_CONNECT_TIMEOUT (1-300).
fn connect_timeout() -> Result<u64, Fail> {
    match env::var("GPUSHIFT_CONNECT_TIMEOUT") {
        Err(_) => Ok(DEFAULT_CONNECT_TIMEOUT),
        Ok(v) => match v.parse::<u64>() {
            Ok(n) if (1..=300).contains(&n) => Ok(n),
            _ => Err(
                "GPUSHIFT_CONNECT_TIMEOUT must be a whole number of seconds from 1 to 300".into(),
            ),
        },
    }
}
/// Options shared by ssh and scp. Host-key checking stays strict.
fn common_ssh_opts(p: &Profile, timeout: u64) -> Vec<String> {
    let mut a: Vec<String> = vec![
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        format!("ConnectTimeout={timeout}"),
        "-o".into(),
        "StrictHostKeyChecking=yes".into(),
        // Detect a worker that vanishes mid-job instead of hanging forever.
        "-o".into(),
        "ServerAliveInterval=5".into(),
        "-o".into(),
        "ServerAliveCountMax=3".into(),
    ];
    // Optional dedicated known_hosts file (useful for per-project trust and tests).
    if let Ok(k) = env::var("GPUSHIFT_KNOWN_HOSTS") {
        if valid_path(&k) {
            a.push("-o".into());
            a.push(format!("UserKnownHostsFile={k}"));
        }
    }
    if !p.identity.is_empty() && p.identity != "-" {
        a.push("-i".into());
        a.push(p.identity.clone());
    }
    a
}
fn ssh_args(p: &Profile, timeout: u64) -> Vec<String> {
    let mut a = common_ssh_opts(p, timeout);
    a.push("-p".into());
    a.push(p.port.to_string());
    a.push(format!("{}@{}", p.user, p.host));
    a
}

/// What went wrong at the SSH layer, worked out from ssh's own error text.
struct Diagnosis {
    code: i32,
    reason: &'static str,
    hint: String,
}
fn classify(stderr: &str, p: &Profile) -> Option<Diagnosis> {
    let e = stderr.to_ascii_lowercase();
    let d = |code, reason, hint: String| Some(Diagnosis { code, reason, hint });
    if e.contains("host key verification failed")
        || e.contains("remote host identification has changed")
    {
        return d(EXIT_REJECTED, "host key not trusted",
            format!("Verify the worker's fingerprint, then add it to known_hosts (ssh -p {} {}@{} once, interactively). Never disable host-key checking.", p.port, p.user, p.host));
    }
    if e.contains("permission denied") || e.contains("too many authentication failures") {
        return d(EXIT_REJECTED, "authentication failed",
            format!("Check the user ({}) and key path ({}) in the profile, and that the key is in the worker's authorized_keys.", p.user, p.identity));
    }
    if e.contains("could not resolve hostname") || e.contains("name or service not known") {
        return d(
            EXIT_UNREACHABLE,
            "host name did not resolve",
            format!(
                "Check the host field ({}). Provider IPs often change after a restart.",
                p.host
            ),
        );
    }
    if e.contains("connection refused") {
        return d(EXIT_UNREACHABLE, "connection refused",
            format!("Nothing is accepting SSH on port {}. Is the instance running, and is the port mapping current?", p.port));
    }
    if e.contains("banner exchange") {
        return d(EXIT_UNREACHABLE, "no SSH response from worker",
            "A TCP connection opened but SSH never answered. The instance may be booting, overloaded, or behind a broken port forward.".into());
    }
    if e.contains("not responding") {
        // ServerAlive keepalives went unanswered after the session started.
        return d(EXIT_UNREACHABLE, "connection lost (worker stopped responding)",
            "The worker froze or its network dropped mid-session. Any remote job may be incomplete; do not trust partial output.".into());
    }
    if e.contains("timed out") || e.contains("timeout") {
        return d(EXIT_UNREACHABLE, "connection timed out",
            "No reply at all. Check that the instance is running and that a firewall or security group allows your IP.".into());
    }
    if e.contains("network is unreachable") || e.contains("no route to host") {
        return d(
            EXIT_UNREACHABLE,
            "no network route to worker",
            "Check your own network/VPN, then the worker's address.".into(),
        );
    }
    if e.contains("connection reset")
        || e.contains("connection closed")
        || e.contains("closed by remote host")
        || e.contains("broken pipe")
        || e.contains("not responding")
        || e.contains("lost connection")
    {
        return d(EXIT_UNREACHABLE, "connection lost",
            "The connection dropped. Any remote job may be incomplete; do not trust partial output. Check whether the instance was stopped, preempted, or ran out of memory.".into());
    }
    None
}

/// Run ssh or scp. stdout passes straight through (live output); stderr is
/// echoed live AND captured so failures can be diagnosed.
fn run_transport(
    program: &str,
    args: &[String],
    p: &Profile,
    quiet_stdout: bool,
) -> Result<(), Fail> {
    let timeout = connect_timeout()?;
    let started = Instant::now();
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(if quiet_stdout {
            Stdio::null()
        } else {
            Stdio::inherit()
        })
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            Fail::from(format!(
                "Could not run {program}: {e}. Is OpenSSH installed?"
            ))
        })?;
    let mut captured = String::new();
    if let Some(err) = child.stderr.take() {
        for line in BufReader::new(err).lines().map_while(Result::ok) {
            if !quiet_stdout {
                eprintln!("{line}");
            }
            captured.push_str(&line);
            captured.push('\n');
        }
    }
    let status = child
        .wait()
        .map_err(|e| Fail::from(format!("{program}: {e}")))?;
    if status.success() {
        return Ok(());
    }
    let elapsed = started.elapsed();
    let exit = status
        .code()
        .map_or("killed by signal".into(), |c| c.to_string());
    // ssh reserves 255 for its own errors; scp reports them through stderr.
    let transport_error = program == "scp" || status.code() == Some(255);
    let diagnosis = if transport_error {
        classify(&captured, p)
    } else {
        None
    };
    let (code, headline, hint) = match diagnosis {
        Some(d) => {
            let label = if d.code == EXIT_UNREACHABLE {
                "worker unreachable"
            } else {
                "worker rejected connection"
            };
            (d.code, format!("{label} ({})", d.reason), d.hint)
        }
        None if program == "ssh" && status.code() == Some(255) => (
            EXIT_UNREACHABLE,
            "worker unreachable (unrecognised SSH error)".into(),
            "See the ssh line above. Run `ssh -v` with the same host and port for detail.".into(),
        ),
        None => (
            EXIT_REMOTE_FAILED,
            format!("remote command failed (exit {exit})"),
            "The worker was reached; the command itself failed. See its output above.".into(),
        ),
    };
    let last_error = captured
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("(none)");
    Err(Fail {
        code,
        message: format!(
            "{headline}\n  profile:  {}\n  target:   {}@{}:{}\n  timeout:  {timeout}s\n  elapsed:  {:.2}s\n  {program}:{}{last_error}\n  hint:     {hint}",
            p.id, p.user, p.host, p.port,
            elapsed.as_secs_f64(),
            " ".repeat(10usize.saturating_sub(program.len() + 1)),
        ),
    })
}
fn ssh(p: &Profile, remote: &str) -> Result<(), Fail> {
    let mut args = ssh_args(p, connect_timeout()?);
    args.push(remote.into());
    run_transport("ssh", &args, p, false)
}
fn scp(p: &Profile, src: &str, dst: &str, download: bool, remote_path: &str) -> Result<(), Fail> {
    let mut args = common_ssh_opts(p, connect_timeout()?);
    args.push("-P".into());
    args.push(p.port.to_string());
    let remote = format!("{}@{}:{}", p.user, p.host, remote_path);
    if download {
        args.push("-r".into());
        args.push(remote);
        args.push(dst.into());
    } else {
        args.push(src.into());
        args.push(remote);
    }
    run_transport("scp", &args, p, false)
}
/// Each render gets its own remote directory, so concurrent or failed jobs
/// never share or delete each other's files.
fn render_workspace(job: &str) -> String {
    format!("/tmp/gpushift/jobs/{job}")
}
/// One-line machine-readable verdict on stdout, diagnostics on stderr,
/// and an exit code that matches the verdict. Never reports success for a
/// worker it could not use.
fn connection_status(p: &Profile) -> Result<(), Fail> {
    let mut args = ssh_args(p, connect_timeout()?);
    args.push("true".into());
    match run_transport("ssh", &args, p, true) {
        Ok(()) => {
            println!("REACHABLE\t{}", p.id);
            Ok(())
        }
        Err(f) => {
            // The failure might be network, authentication, an offline VM, or deletion.
            let verdict = match f.code {
                EXIT_REJECTED => "REJECTED",
                EXIT_UNREACHABLE => "UNREACHABLE",
                _ => "ERROR",
            };
            println!("{verdict}\t{}", p.id);
            Err(f)
        }
    }
}

fn remove_profile(id: &str) -> Result<(), Fail> {
    // Removes only the local TSV entry; does NOT destroy or stop a cloud instance.
    let path = config_path();
    let contents = fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let mut found = 0;
    let kept: Vec<&str> = contents
        .lines()
        .filter(|line| {
            let matches = !line.starts_with('#') && line.split('\t').next() == Some(id);
            if matches {
                found += 1;
            }
            !matches
        })
        .collect();
    if found != 1 {
        return Err(
            format!("Expected one profile named {id}, found {found}; no changes made").into(),
        );
    }
    let backup = path.with_extension("tsv.bak");
    fs::copy(&path, &backup).map_err(|e| format!("Backup failed: {e}"))?;
    let mut revised = kept.join("\n");
    revised.push('\n');
    fs::write(&path, revised).map_err(|e| format!("Failed to update profiles: {e}"))?;
    println!("REMOVED_LOCAL_PROFILE\t{id}");
    println!("Backup: {}", backup.display());
    Ok(())
}

fn probe(p: &Profile) -> Result<(), Fail> {
    let cmd = match p.vendor.as_str() {
        "NVIDIA" => {
            "nvidia-smi --query-gpu=name,memory.total,utilization.gpu --format=csv,noheader"
        }
        "AMD" => "(rocm-smi --showproductname --showmeminfo vram || rocminfo | head -35)",
        _ => "(xpu-smi discovery || sycl-ls || lspci | grep -i -E 'intel.*(graphics|gaudi)')",
    };
    ssh(p, cmd)
}
fn telemetry(p: &Profile) -> Result<(), Fail> {
    let cmd = match p.vendor.as_str() {
        "NVIDIA" => "nvidia-smi --query-gpu=name,memory.total,memory.used,utilization.gpu,temperature.gpu,power.draw --format=csv,noheader,nounits",
        "AMD" => "rocm-smi --showproductname --showuse --showmemuse --showtemp --showpower",
        "Intel" => "xpu-smi stats",
        _ => return Err("Unsupported GPU vendor".into()),
    };
    ssh(p, cmd)
}
fn ai(p: &Profile) -> Result<(), Fail> {
    // Noninteractive SSH does not activate the container's login environment.
    // Probe common interpreter paths without assuming all providers use Vast.ai's venv.
    let cmd = r#"for py in /venv/main/bin/python /opt/venv/bin/python python3 python; do
        if command -v "$py" >/dev/null 2>&1 && "$py" -c 'import torch' >/dev/null 2>&1; then
            "$py" -c 'import torch; print("PyTorch:", torch.__version__); print("CUDA/ROCm available:", torch.cuda.is_available()); print("Devices:", torch.cuda.device_count()); print("Device name:", torch.cuda.get_device_name(0) if torch.cuda.is_available() else "No PyTorch GPU found")'
            exit $?
        fi
    done
    echo 'No Python interpreter with PyTorch found on remote worker' >&2
    exit 127"#;
    ssh(p, cmd)
}

fn render(p: &Profile, file: &str, frame: u32, out: &str) -> Result<(), Fail> {
    if frame == 0 {
        return Err("Frame number must be positive".into());
    }
    if !file.ends_with(".blend") || !std::path::Path::new(file).is_file() {
        return Err("Provide an existing .blend file".into());
    }
    fs::create_dir_all(out).map_err(|e| e.to_string())?;
    // Unique per invocation; no shared output deletion and no user-supplied remote paths.
    let job = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_nanos()
    );
    let workspace = render_workspace(&job);
    ssh(p, &format!("mkdir -p {workspace}/output"))?;
    scp(p, file, "", false, &format!("{workspace}/input.blend"))?;
    ssh(
        p,
        &format!("blender -b {workspace}/input.blend -o {workspace}/output/frame_##### -f {frame}"),
    )?;
    scp(p, "", out, true, &format!("{workspace}/output/"))?;
    let local_output = std::path::Path::new(out).join("output");
    let has_render = fs::read_dir(&local_output)
        .map_err(|e| format!("Render output missing: {e}"))?
        .filter_map(Result::ok)
        .any(|e| e.path().is_file());
    if !has_render {
        return Err("No rendered files were downloaded".into());
    }
    println!("Render transferred to {}", local_output.display());
    Ok(())
}
fn stream(p: &Profile) -> Result<(), Fail> {
    if p.stream_host.is_empty() || p.stream_host == "-" {
        return Err("No stream_host configured for this profile".into());
    }
    // Moonlight's host pairing and Sunshine host setup must be completed separately.
    println!(
        "Opening Moonlight. Pair/select host {} in the Moonlight UI.",
        p.stream_host
    );
    let status = Command::new("open")
        .args(["-a", "Moonlight"])
        .status()
        .map_err(|e| format!("Cannot launch Moonlight: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("Moonlight launch failed: {status}").into())
    }
}
fn usage() {
    eprintln!("GPUShift CLI\n  gpushift list\n  gpushift status <id>\n  gpushift remove <id> --yes\n  gpushift probe <id>\n  gpushift telemetry <id>\n  gpushift ai <id>\n  gpushift render <id> <file.blend> <frame> <output-directory>\n  gpushift stream <id>\n  gpushift doctor\n  gpushift vast offers\n  gpushift vast instances\nProfiles: $GPUSHIFT_PROFILES or ~/.config/gpushift/profiles.tsv\nExit codes: 0 ok, 1 usage/config error, 2 worker unreachable or connection lost,\n            3 remote command failed, 4 worker rejected SSH (auth or host key)\nEnv: GPUSHIFT_CONNECT_TIMEOUT (seconds, default 10), GPUSHIFT_KNOWN_HOSTS (known_hosts file)");
}
// Read-only Vast.ai discovery, delegated to the official Vast.ai CLI.
// Never pass credentials through GPUShift config or CLI arguments.
fn vast_binary() -> PathBuf {
    if let Ok(path) = env::var("VASTAI_BIN") {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    if let Ok(home) = env::var("HOME") {
        let path = PathBuf::from(home).join(".local/bin/vastai");
        if path.is_file() {
            return path;
        }
    }
    for name in ["/opt/homebrew/bin/vastai", "/usr/local/bin/vastai"] {
        let path = PathBuf::from(name);
        if path.is_file() {
            return path;
        }
    }
    PathBuf::from("vastai")
}
fn vast_command(args: &[String]) -> Result<(), Fail> {
    let subcommand = args.get(2).map(|s| s.as_str()).unwrap_or("");
    let flags: Vec<&str> = match subcommand {
        "offers" => vec![
            "search",
            "offers",
            "num_gpus=1 rentable=true",
            "--limit",
            "10",
        ],
        "instances" => vec!["show", "instances"],
        _ => return Err("Usage: gpushift vast offers | gpushift vast instances".into()),
    };
    if args.len() != 3 {
        return Err("Usage: gpushift vast offers | gpushift vast instances".into());
    }
    let status = Command::new(vast_binary()).args(flags).status()
        .map_err(|e| format!("Vast.ai CLI unavailable ({e}). Install from https://cloud.vast.ai/cli/ then run `vastai set api-key` locally."))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("Vast.ai command exited with {status}").into())
    }
}

fn run() -> Result<(), Fail> {
    let a: Vec<String> = env::args().collect();
    if a.len() < 2 {
        usage();
        return Err("Missing command".into());
    }
    if a[1] == "--help" || a[1] == "-h" || a[1] == "help" {
        usage();
        return Ok(());
    }
    if a[1] == "doctor" {
        println!(
            "GPUShift CLI: OK\nProfiles: {}\nssh installed: {}\nscp installed: {}",
            config_path().display(),
            Command::new("ssh")
                .arg("-V")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok(),
            Command::new("scp")
                .arg("-h")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok()
        );
        return Ok(());
    }
    if a[1] == "vast" {
        return vast_command(&a);
    }
    let profiles = load()?;
    if a[1] == "list" {
        for p in &profiles {
            println!("{}\t{}\t{}\t{}", p.id, p.vendor, p.label, p.host)
        }
        return Ok(());
    }
    if a.len() < 3 {
        usage();
        return Err("Missing profile ID".into());
    }
    if a[1] == "remove" {
        if a.len() != 4 || a[3] != "--yes" {
            return Err("To remove a local profile, use: gpushift remove <id> --yes (does not delete cloud resources)".into());
        }
        selected(&profiles, &a[2])?;
        return remove_profile(&a[2]);
    }
    let p = selected(&profiles, &a[2])?;
    match a[1].as_str() {
        "status" => connection_status(p),
        "probe" => probe(p),
        "telemetry" => telemetry(p),
        "ai" => ai(p),
        "stream" => stream(p),
        "render" => {
            if a.len() != 6 {
                usage();
                return Err("render needs a file, frame, and output directory".into());
            }
            let frame = a[4]
                .parse::<u32>()
                .map_err(|_| "Invalid frame number".to_string())?;
            render(p, &a[3], frame, &a[5])
        }
        _ => {
            usage();
            Err(format!("Unknown command: {}", a[1]).into())
        }
    }
}
fn main() {
    let code = match run() {
        Ok(()) => EXIT_OK,
        Err(f) => {
            eprintln!("GPUShift error: {}", f.message);
            f.code
        }
    };
    let _ = std::io::stdout().flush();
    std::process::exit(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn profile_tokens_reject_unsafe_characters() {
        for value in ["", "host name", "host;true", "host\nname"] {
            assert!(!valid_token(value));
        }
        assert!(valid_token("gpu.example.com"));
    }
    #[test]
    fn ssh_arguments_enforce_host_key_checking() {
        let p = Profile {
            id: "test".into(),
            vendor: "NVIDIA".into(),
            label: "test".into(),
            host: "example.com".into(),
            port: 22,
            user: "ubuntu".into(),
            identity: "-".into(),
            stream_host: "-".into(),
        };
        let args = ssh_args(&p, 10);
        assert!(args
            .windows(2)
            .any(|w| w == ["-o", "StrictHostKeyChecking=yes"]));
        assert_eq!(args.last().unwrap(), "ubuntu@example.com");
    }
    fn profile_line(id: &str) -> String {
        format!("{id}\tNVIDIA\tRTX worker\tgpu.example.com\t22\tubuntu\t-\t-")
    }
    #[test]
    fn parser_accepts_valid_profile_and_comments() {
        let input = format!("# comment\n{}\n", profile_line("gpu1"));
        let profiles = parse_profiles(&input).unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].id, "gpu1");
    }
    #[test]
    fn parser_rejects_duplicates() {
        let line = profile_line("gpu1");
        assert!(parse_profiles(&format!("{line}\n{line}"))
            .unwrap_err()
            .contains("duplicate"));
    }
    #[test]
    fn parser_rejects_missing_fields() {
        assert!(parse_profiles("gpu1\tNVIDIA").is_err());
    }
    #[test]
    fn parser_rejects_invalid_vendor_and_ports() {
        assert!(parse_profiles(&profile_line("gpu1").replace("NVIDIA", "OTHER")).is_err());
        assert!(parse_profiles(&profile_line("gpu1").replace("\t22\t", "\t0\t")).is_err());
        assert!(parse_profiles(&profile_line("gpu1").replace("\t22\t", "\tnotaport\t")).is_err());
    }
    #[test]
    fn parser_rejects_unsafe_host_and_user() {
        let line = profile_line("gpu1");
        assert!(parse_profiles(&line.replace("gpu.example.com", "-oProxyCommand")).is_err());
        assert!(parse_profiles(&line.replace("ubuntu", "-F")).is_err());
        assert!(parse_profiles(&line.replace("gpu.example.com", "gpu;evil")).is_err());
    }
    #[test]
    fn parser_rejects_empty_input_and_invalid_id() {
        assert!(parse_profiles("# only comments\n").is_err());
        assert!(parse_profiles(&profile_line("-unsafe")).is_err());
    }
    #[test]
    fn render_workspace_is_isolated() {
        assert_eq!(render_workspace("123-456"), "/tmp/gpushift/jobs/123-456");
        assert_ne!(render_workspace("123-456"), render_workspace("123-457"));
    }
}
