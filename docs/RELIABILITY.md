# Reliability case study: failing honestly

**Status:** Validated by 14 automated tests against a real (throwaway) SSH server and by a scripted demo. See [Evidence](#evidence).

## The problem

GPUShift sends work to cloud GPU machines over SSH. Cloud machines fail in ordinary ways: the instance gets stopped, the IP changes, a firewall drops traffic, a spot instance is preempted halfway through a job.

When that happens, a script calling GPUShift has one thing to go on: the exit code. Before this work, `gpushift status` got that wrong:

```
$ gpushift status dead
UNREACHABLE	dead
$ echo $?
0
```

The command printed "unreachable" but exited **0 (success)**. So `gpushift status w && gpushift render w ...` would go ahead and start a render on a dead worker. Other commands did fail, but every failure used exit 1, the same code as a typo in the arguments, and the SSH error text went to the terminal without any context.

## The contract

Every GPUShift command now follows these rules. Scripts and the macOS app depend on them.

| Exit | Meaning | Example |
|---|---|---|
| `0` | Success | Worker answered, command finished |
| `1` | Usage or config error. No network call was made. | Unknown profile, bad timeout value |
| `2` | Worker unreachable, or the connection dropped mid-job | Instance stopped, firewalled, preempted |
| `3` | Worker reached, but the remote command failed | `nvidia-smi` missing, render crashed |
| `4` | Worker answered but refused SSH | Wrong key, host key changed |

Additional rules:

- **stdout carries only the result.** `status` prints exactly one verdict line: `REACHABLE`, `UNREACHABLE`, or `REJECTED`, then a TAB and the profile id.
- **stderr carries the diagnosis.** Each failure reports the profile, the target `user@host:port`, the timeout, the elapsed time, the last SSH error line, and a hint about what to check.
- **Nothing waits forever.** `ConnectTimeout` limits the connection and banner wait, which defaults to 10s and can be set with `GPUSHIFT_CONNECT_TIMEOUT`. SSH keepalives (`ServerAliveInterval=5`, `ServerAliveCountMax=3`) catch a worker that freezes after the session has started.
- **Host-key checking stays strict.** `GPUSHIFT_KNOWN_HOSTS` can point to a dedicated known_hosts file, but there is no option to turn checking off.

Here is a failure, as captured from the demo script:

```
$ gpushift status stopped
UNREACHABLE	stopped
GPUShift error: worker unreachable (connection refused)
  profile:  stopped
  target:   ubuntu@127.0.0.1:34153
  timeout:  3s
  elapsed:  0.01s
  ssh:      ssh: connect to host 127.0.0.1 port 34153: Connection refused
  hint:     Nothing is accepting SSH on port 34153. Is the instance running, and is the port mapping current?
$ echo $?
2
```

## How the failures are reproduced

Each test in `backend/tests/reliability.rs` runs the real `gpushift` binary as a subprocess and checks three things: the exit code, the stderr content, and the elapsed time. Tests that need a live server start a private `sshd` on 127.0.0.1 with generated keys, so no system config is touched. `sshd_config`'s `ForceCommand` stands in for a worker that misbehaves.

| Scenario | How it is simulated | Expected |
|---|---|---|
| Healthy worker (control) | Throwaway sshd, trusted key | `0`, `REACHABLE` |
| Instance stopped | A port with nothing listening | `2`, refused, under 5s |
| Firewalled / unroutable | `192.0.2.1` (reserved TEST-NET), 2s timeout | `2`, under 8s |
| Host name typo | `*.invalid` (guaranteed not to resolve) | `2`, "did not resolve" |
| Booting / wedged | TCP server that accepts and never speaks | `2`, waits about the timeout and then stops |
| Drops during handshake | Server sends an SSH banner, then closes | `2` |
| Preempted mid-job | `ForceCommand` prints output, then kills its own session | `2`, partial output shown, "may be incomplete" |
| Upload crashes mid-file | Worker's SFTP server is killed after 1 MiB of a 64 MiB `.blend` | `2`, no "Render transferred", nothing downloaded |
| Frozen mid-job | `ForceCommand` sends `SIGSTOP` to its own session | `2` via keepalive, about 20s instead of hanging |
| Wrong SSH key | Profile points to an unauthorised key | `4`, `REJECTED` |
| Host key changed | known_hosts holds a different key | `4`, never connects |
| Remote command fails | `ForceCommand` exits 127 | `3`, kept separate from `2` |
| Bad timeout value | `GPUSHIFT_CONNECT_TIMEOUT=forever` | `1`, no network call |
| Unknown profile | `status nope` | `1` |

The healthy control matters. It shows the tests can tell success from failure, rather than passing because everything fails.

**The tests catch the original bug.** Run against the code from before this change, 12 of the original 13 fail. The first one fails with `exit=0 … UNREACHABLE dead`.

## Evidence

- **Tests:** `cd backend && GPUSHIFT_REQUIRE_SSHD=1 cargo test --test reliability`. With OpenSSH 9.6 on Linux, all 14 pass, about 21s per run.
- **CI:** `.github/workflows/reliability.yml` installs OpenSSH and runs the suite with `GPUSHIFT_REQUIRE_SSHD=1`. In that mode, a missing sshd fails the build instead of quietly skipping tests. It then runs the demo.
- **Demo:** `./scripts/reliability-demo.sh` plays the main failures as a terminal session. Its own exit code is nonzero if any scenario returns the wrong code.

## Design decisions

- **Why classify SSH's error text?** `ssh` uses exit code 255 for every connection-level failure, so the exit code alone can't tell "stopped" from "wrong key". Those two cases need different fixes, so they get different codes (2 and 4). The tradeoff is that this depends on OpenSSH's English messages. Unrecognised 255 errors still fall back to exit 2 with the raw SSH line, so nothing is silently treated as success.
- **Why still print partial output?** When a job dies mid-run, the output it already produced is useful for debugging. GPUShift shows it and then exits 2, so the partial result is never mistaken for a finished one.
- **Why no automatic retries?** In v0.1 the caller decides. Retrying a render that may have partly run is not safe until jobs are idempotent.

## Known limits

- A remote command that itself exits 255 is treated as a connection failure. That is SSH's protocol, not something GPUShift can distinguish.
- The macOS app was updated to read the new exit codes. It has not been compiled in this Linux environment yet.
- The render upload test writes a job folder under `/tmp/gpushift/jobs/` on the machine running the tests, because the test worker is local. The test deletes it afterwards.

## Next

Retries with backoff for idempotent commands (`status`, `probe`) and a `--json` error format.
