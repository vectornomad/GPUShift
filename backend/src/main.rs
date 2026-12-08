//! GPUShift v0.1: provider-neutral SSH GPU workload router.
//! No third party crates. Does not pretend remote GPUs are native Metal devices.
use std::{
    env, fs, io,
    path::PathBuf,
    process::{Command, Stdio},
};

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
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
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
        if x[0].starts_with('-') { return Err(format!("Line {}: invalid profile ID", i + 1)); }
        let port = x[4]
            .parse::<u16>()
            .map_err(|_| format!("Line {}: invalid port", i + 1))?;
        if port == 0
            || !valid_token(x[0])
            || !valid_token(x[1])
            || !valid_token(x[3]) || x[3].starts_with('-')
            || !valid_token(x[5]) || x[5].starts_with('-')
            || !valid_path(x[6]) || x[6].starts_with('-') && x[6] != "-"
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
fn ssh_args(p: &Profile) -> Vec<String> {
    let mut a = vec![
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ConnectTimeout=10".into(),
        "-o".into(),
        "StrictHostKeyChecking=yes".into(),
        "-p".into(),
        p.port.to_string(),
    ];
    if !p.identity.is_empty() && p.identity != "-" {
        a.push("-i".into());
        a.push(p.identity.clone());
    }
    a.push(format!("{}@{}", p.user, p.host));
    a
}
fn ssh(p: &Profile, remote: &str) -> Result<(), String> {
    let mut args = ssh_args(p);
    args.push(remote.into());
    let status = Command::new("ssh")
        .args(&args)
        .status()
        .map_err(|e| format!("ssh: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("SSH exited with {status}"))
    }
}
fn scp(p: &Profile, src: &str, dst: &str, download: bool, remote_path: &str) -> Result<(), String> {
    let mut args = vec![
        "-o".into(), "BatchMode=yes".into(),
        "-o".into(), "StrictHostKeyChecking=yes".into(),
        "-P".into(), p.port.to_string(),
    ];
    if p.identity != "-" && !p.identity.is_empty() {
        args.push("-i".into());
        args.push(p.identity.clone());
    }
    let remote = format!("{}@{}:{}", p.user, p.host, remote_path);
    if download {
        args.push("-r".into());
        args.push(remote);
        args.push(dst.into());
    } else {
        args.push(src.into());
        args.push(remote);
    }
    let status = Command::new("scp").args(args).status()
        .map_err(|e| format!("scp: {e}"))?;
    if status.success() { Ok(()) } else { Err(format!("SCP exited with {status}")) }
}
fn render_workspace(job: &str) -> String {
    format!("/tmp/gpushift/jobs/{job}")
}
fn connection_status(p: &Profile) -> Result<(), String> {
    let mut args = ssh_args(p);
    args.push("true".into());
    let output = Command::new("ssh").args(args).output()
        .map_err(|e| format!("Could not invoke SSH: {e}"))?;
    if output.status.success() {
        println!("REACHABLE\t{}", p.id);
    } else {
        println!("UNREACHABLE\t{}", p.id);
    }
    // The failure might be network, authentication, an offline VM, or deletion.
    if output.status.success() { Ok(()) } else { Err(format!("Worker {} unreachable (SSH exited with {})", p.id, output.status)) }
}

fn remove_profile(id: &str) -> Result<(), String> {
    // Removes only the local TSV entry; does NOT destroy or stop a cloud instance.
    let path = config_path();
    let contents = fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let mut found = 0;
    let kept: Vec<&str> = contents.lines().filter(|line| {
        let matches = !line.starts_with('#') && line.split('\t').next() == Some(id);
        if matches { found += 1; }
        !matches
    }).collect();
    if found != 1 {
        return Err(format!("Expected one profile named {id}, found {found}; no changes made"));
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

fn probe(p: &Profile) -> Result<(), String> {
    let cmd = match p.vendor.as_str() {
        "NVIDIA" => {
            "nvidia-smi --query-gpu=name,memory.total,utilization.gpu --format=csv,noheader"
        }
        "AMD" => "(rocm-smi --showproductname --showmeminfo vram || rocminfo | head -35)",
        _ => "(xpu-smi discovery || sycl-ls || lspci | grep -i -E 'intel.*(graphics|gaudi)')",
    };
    ssh(p, cmd)
}
fn telemetry(p: &Profile) -> Result<(), String> {
    let cmd = match p.vendor.as_str() {
        "NVIDIA" => "nvidia-smi --query-gpu=name,memory.total,memory.used,utilization.gpu,temperature.gpu,power.draw --format=csv,noheader,nounits",
        "AMD" => "rocm-smi --showproductname --showuse --showmemuse --showtemp --showpower",
        "Intel" => "xpu-smi stats",
        _ => return Err("Unsupported GPU vendor".into()),
    };
    ssh(p, cmd)
}
fn ai(p: &Profile) -> Result<(), String> {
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

fn render(p: &Profile, file: &str, frame: u32, out: &str) -> Result<(), String> {
    if frame == 0 { return Err("Frame number must be positive".into()); }
    if !file.ends_with(".blend") || !std::path::Path::new(file).is_file() {
        return Err("Provide an existing .blend file".into());
    }
    fs::create_dir_all(out).map_err(|e| e.to_string())?;
    // Unique per invocation; no shared output deletion and no user-supplied remote paths.
    let job = format!("{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| e.to_string())?.as_nanos());
    let workspace = render_workspace(&job);
    ssh(p, &format!("mkdir -p {workspace}/output"))?;
    scp(p, file, "", false, &format!("{workspace}/input.blend"))?;
    ssh(p, &format!("blender -b {workspace}/input.blend -o {workspace}/output/frame_##### -f {frame}"))?;
    scp(p, "", out, true, &format!("{workspace}/output/"))?;
    let local_output = std::path::Path::new(out).join("output");
    let has_render = fs::read_dir(&local_output)
        .map_err(|e| format!("Render output missing: {e}"))?
        .filter_map(Result::ok).any(|e| e.path().is_file());
    if !has_render { return Err("No rendered files were downloaded".into()); }
    println!("Render transferred to {}", local_output.display());
    Ok(())
}
fn stream(p: &Profile) -> Result<(), String> {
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
        Err(format!("Moonlight launch failed: {status}"))
    }
}
fn usage() {
    eprintln!("GPUShift CLI\n  gpushift list\n  gpushift status <id>\n  gpushift remove <id> --yes\n  gpushift probe <id>\n  gpushift telemetry <id>\n  gpushift ai <id>\n  gpushift render <id> <file.blend> <frame> <output-directory>\n  gpushift stream <id>\n  gpushift doctor\n  gpushift vast offers\n  gpushift vast instances\nProfiles: $GPUSHIFT_PROFILES or ~/.config/gpushift/profiles.tsv");
}
// Read-only Vast.ai discovery, delegated to the official Vast.ai CLI.
// Never pass credentials through GPUShift config or CLI arguments.
fn vast_binary() -> PathBuf {
    if let Ok(path) = env::var("VASTAI_BIN") {
        if !path.is_empty() { return PathBuf::from(path); }
    }
    if let Ok(home) = env::var("HOME") {
        let path = PathBuf::from(home).join(".local/bin/vastai");
        if path.is_file() { return path; }
    }
    for name in ["/opt/homebrew/bin/vastai", "/usr/local/bin/vastai"] {
        let path = PathBuf::from(name);
        if path.is_file() { return path; }
    }
    PathBuf::from("vastai")
}
fn vast_command(args: &[String]) -> Result<(), String> {
    let subcommand = args.get(2).map(|s| s.as_str()).unwrap_or("");
    let flags: Vec<&str> = match subcommand {
        "offers" => vec!["search", "offers", "num_gpus=1 rentable=true", "--limit", "10"],
        "instances" => vec!["show", "instances"],
        _ => return Err("Usage: gpushift vast offers | gpushift vast instances".into()),
    };
    if args.len() != 3 {
        return Err("Usage: gpushift vast offers | gpushift vast instances".into());
    }
    let status = Command::new(vast_binary()).args(flags).status()
        .map_err(|e| format!("Vast.ai CLI unavailable ({e}). Install from https://cloud.vast.ai/cli/ then run `vastai set api-key` locally."))?;
    if status.success() { Ok(()) }
    else { Err(format!("Vast.ai command exited with {status}")) }
}

fn run() -> Result<(), String> {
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
    if a[1] == "vast" { return vast_command(&a); }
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
            Err(format!("Unknown command: {}", a[1]))
        }
    }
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
        let p = Profile { id:"test".into(), vendor:"NVIDIA".into(), label:"test".into(),
          host:"example.com".into(), port:22, user:"ubuntu".into(),
          identity:"-".into(), stream_host:"-".into() };
        let args=ssh_args(&p);
        assert!(args.windows(2).any(|w| w==["-o", "StrictHostKeyChecking=yes"]));
        assert_eq!(args.last().unwrap(), "ubuntu@example.com");
    }
    fn profile_line(id: &str) -> String {
        format!("{id}\\tNVIDIA\\tRTX worker\\tgpu.example.com\\t22\\tubuntu\\t-\\t-")
            .replace("\\t", "\t")
    }
    #[test]
    fn parser_accepts_valid_profile_and_comments() {
        let input = format!("# comment\\n{}\\n", profile_line("gpu1"));
        let profiles = parse_profiles(&input).unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].id, "gpu1");
    }
    #[test]
    fn parser_rejects_duplicates() {
        let line = profile_line("gpu1");
        assert!(parse_profiles(&format!("{line}\\n{line}")).unwrap_err().contains("duplicate"));
    }
    #[test]
    fn parser_rejects_missing_fields() {
        assert!(parse_profiles("gpu1\\tNVIDIA").is_err());
    }
    #[test]
    fn parser_rejects_invalid_vendor_and_ports() {
        assert!(parse_profiles(&profile_line("gpu1").replace("NVIDIA", "OTHER")).is_err());
        assert!(parse_profiles(&profile_line("gpu1").replace("\\t22\\t", "\\t0\\t")).is_err());
        assert!(parse_profiles(&profile_line("gpu1").replace("\\t22\\t", "\\tnotaport\\t")).is_err());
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
        assert!(parse_profiles("# only comments\\n").is_err());
        assert!(parse_profiles(&profile_line("-unsafe")).is_err());
    }
    #[test]
    fn render_workspace_is_isolated() {
        assert_eq!(render_workspace("123-456"), "/tmp/gpushift/jobs/123-456");
        assert_ne!(render_workspace("123-456"), render_workspace("123-457"));
    }
    #[test]
    fn quote_escapes_single_quotes() {
        assert_eq!(quote("a'b"), "'a'\\''b'");
    }
}
fn main() {
    if let Err(e) = run() {
        eprintln!("GPUShift error: {e}");
        std::process::exit(1)
    }
}
