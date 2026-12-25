# Environment check (T-0.1)

- **Date:** 2026-12-25
- **Machine:** Windows 11 Home, WSL2, Ubuntu 24.04 distribution. Repo at `/home/a/code/emberkv`.

Results below are copied verbatim from each command; line breaks in results are written as `<br>`.

| Command | Result, verbatim | Pass |
|---|---|---|
| `uname -sr` | `Linux 6.18.58.1-microsoft-standard-WSL2` | Pass (from 6.1) |
| `cat /etc/os-release` | `PRETTY_NAME="Ubuntu 24.04.5 LTS"`<br>`NAME="Ubuntu"`<br>`VERSION_ID="24.04"`<br>`VERSION="24.04.5 LTS (Noble Numbat)"`<br>`VERSION_CODENAME=noble`<br>`ID=ubuntu`<br>`ID_LIKE=debian`<br>`HOME_URL="https://www.ubuntu.com/"`<br>`SUPPORT_URL="https://help.ubuntu.com/"`<br>`BUG_REPORT_URL="https://bugs.launchpad.net/ubuntu/"`<br>`PRIVACY_POLICY_URL="https://www.ubuntu.com/legal/terms-and-policies/privacy-policy"`<br>`UBUNTU_CODENAME=noble`<br>`LOGO=ubuntu-logo` | Pass |
| `nproc` | `20` | Pass (from 4) |
| `grep MemTotal /proc/meminfo` | `MemTotal:       14200688 kB` | Pass (from 7,500,000 kB) |
| `df -h .` | `Filesystem      Size  Used Avail Use% Mounted on`<br>`/dev/sdf       1007G  3.4G  953G   1% /` | Pass (953 GB free) |
| `git --version` | `git version 2.43.0` | Pass |
| `git config user.name && git config user.email` | `a`<br>`nguyenngocquang296@gmail.com` | Pass |
| `gcc --version` | `gcc (Ubuntu 13.3.0-6ubuntu2~24.04.2) 13.3.0`<br>`Copyright (C) 2023 Free Software Foundation, Inc.`<br>`This is free software; see the source for copying conditions.  There is NO`<br>`warranty; not even for MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.` | Pass |
| `rustup --version` | `rustup 1.29.4 (373310ae7 2026-12-15)`<br>`info: This is the version for the rustup toolchain manager, not the rustc compiler.`<br>``info: the currently active `rustc` version is `rustc 1.101.0 (4fe83d837 2026-12-22)` `` | Pass |
| `rustc --version && cargo --version` | `rustc 1.101.0 (4fe83d837 2026-12-22)`<br>`cargo 1.101.0 (6b5fa4792 2026-12-16)` | Pass |
| `cargo fmt --version && cargo clippy --version` | `rustfmt 1.12.0-stable (4fe83d837d 2026-12-22)`<br>`clippy 0.1.101 (4fe83d837d 2026-12-22)` | Pass |
| `cargo search xxhash-rust --limit 1` | `    Updating crates.io index`<br>`xxhash-rust = "0.8.21"    # Implementation of xxhash`<br>`... and 49 crates more (use --limit N to see more)`<br>``note: to learn more about a package, run `cargo info <name>` `` | Pass |
| `cat /proc/sys/kernel/io_uring_disabled` | `0` | Pass |
| `pwd` | `/home/a/code/emberkv` | Pass (not under `/mnt/`) |

No row failed.
