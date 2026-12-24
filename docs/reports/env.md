# Kiểm môi trường (T-0.1)

- **Ngày:** 2026-12-25
- **Máy:** Windows 11 Home, WSL2, bản phân phối Ubuntu 24.04. Repo ở `/home/a/code/emberkv`.

Kết quả dưới đây chép nguyên văn từ từng lệnh; xuống dòng trong kết quả được ghi bằng `<br>`.

| Lệnh | Kết quả nguyên văn | Đạt |
|---|---|---|
| `uname -sr` | `Linux 6.18.58.1-microsoft-standard-WSL2` | Đạt (từ 6.1) |
| `cat /etc/os-release` | `PRETTY_NAME="Ubuntu 24.04.5 LTS"`<br>`NAME="Ubuntu"`<br>`VERSION_ID="24.04"`<br>`VERSION="24.04.5 LTS (Noble Numbat)"`<br>`VERSION_CODENAME=noble`<br>`ID=ubuntu`<br>`ID_LIKE=debian`<br>`HOME_URL="https://www.ubuntu.com/"`<br>`SUPPORT_URL="https://help.ubuntu.com/"`<br>`BUG_REPORT_URL="https://bugs.launchpad.net/ubuntu/"`<br>`PRIVACY_POLICY_URL="https://www.ubuntu.com/legal/terms-and-policies/privacy-policy"`<br>`UBUNTU_CODENAME=noble`<br>`LOGO=ubuntu-logo` | Đạt |
| `nproc` | `20` | Đạt (từ 4) |
| `grep MemTotal /proc/meminfo` | `MemTotal:       14200688 kB` | Đạt (từ 7 500 000 kB) |
| `df -h .` | `Filesystem      Size  Used Avail Use% Mounted on`<br>`/dev/sdf       1007G  3.4G  953G   1% /` | Đạt (còn 953 GB) |
| `git --version` | `git version 2.43.0` | Đạt |
| `git config user.name && git config user.email` | `a`<br>`nguyenngocquang296@gmail.com` | Đạt |
| `gcc --version` | `gcc (Ubuntu 13.3.0-6ubuntu2~24.04.2) 13.3.0`<br>`Copyright (C) 2023 Free Software Foundation, Inc.`<br>`This is free software; see the source for copying conditions.  There is NO`<br>`warranty; not even for MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.` | Đạt |
| `rustup --version` | `rustup 1.29.4 (373310ae7 2026-12-15)`<br>`info: This is the version for the rustup toolchain manager, not the rustc compiler.`<br>``info: the currently active `rustc` version is `rustc 1.101.0 (4fe83d837 2026-12-22)` `` | Đạt |
| `rustc --version && cargo --version` | `rustc 1.101.0 (4fe83d837 2026-12-22)`<br>`cargo 1.101.0 (6b5fa4792 2026-12-16)` | Đạt |
| `cargo fmt --version && cargo clippy --version` | `rustfmt 1.12.0-stable (4fe83d837d 2026-12-22)`<br>`clippy 0.1.101 (4fe83d837d 2026-12-22)` | Đạt |
| `cargo search xxhash-rust --limit 1` | `    Updating crates.io index`<br>`xxhash-rust = "0.8.21"    # Implementation of xxhash`<br>`... and 49 crates more (use --limit N to see more)`<br>``note: to learn more about a package, run `cargo info <name>` `` | Đạt |
| `cat /proc/sys/kernel/io_uring_disabled` | `0` | Đạt |
| `pwd` | `/home/a/code/emberkv` | Đạt (không nằm dưới `/mnt/`) |

Không dòng nào không đạt.
