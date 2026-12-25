# Chặng 0: Môi trường và khung repo

Trạng thái spec: ĐÃ DUYỆT

## Mục tiêu

Có một workspace Rust rỗng build được, đúng bố cục ở `architecture.md` mục 3, cùng các script cổng. Sau chặng này, mọi việc về sau đều đi qua cùng một bộ cổng.

## Phạm vi

- Làm: môi trường, git, workspace, lint cho lõi, script cổng.
- Không làm: bất kỳ logic nào của kho.

## Kiểm môi trường

Chạy từng lệnh và ghi kết quả. Lệnh nào không đạt thì dừng và báo.

| Lệnh | Cần thấy |
|---|---|
| `uname -sr` | `Linux`, phiên bản từ 6.1 |
| `cat /etc/os-release` | Tên bản phân phối (Ubuntu 22.04 trở lên là đủ; xem ghi chú về kernel) |
| `nproc` | Từ 4 |
| `grep MemTotal /proc/meminfo` | Từ 7 500 000 kB |
| `df -h .` | Còn từ 20 GB |
| `git --version` | Có git |
| `git config user.name && git config user.email` | Cả hai có giá trị |
| `gcc --version` | Có trình biên dịch C (gói `build-essential`) |
| `rustup --version` | Có rustup |
| `rustc --version && cargo --version` | Có Rust stable |
| `cargo fmt --version && cargo clippy --version` | Có rustfmt và clippy |
| `cargo search xxhash-rust --limit 1` | In được một dòng kết quả (máy tới được crates.io) |
| `cat /proc/sys/kernel/io_uring_disabled` | `0`, hoặc file không tồn tại |
| `pwd` | Không nằm dưới `/mnt/` (trên WSL2, repo phải ở trong hệ file của Linux) |

Ghi chú:

- RAM: trên WSL2, tăng bằng `memory=` trong `%UserProfile%\.wslconfig`.
- Kernel: Ubuntu 22.04 cài trực tiếp trên máy cần kernel HWE từ 6.1.

Thiếu gì thì dừng và báo người. Lệnh cài cần `sudo` nên do người chạy; chúng nằm ở `README.md`, bước 1.

## Ngoại lệ của chặng 0

Chặng này dựng chính bộ cổng, nên vài bước của vòng lặp việc (`process/PROCESS.md` mục 4.2) chưa áp dụng được cho các việc đầu.

- Chặng 0 đã mở sẵn trong `docs/STATE.md`. Không có commit `stage-0: open`.
- "Test" của việc chặng 0 là các lệnh trong Nghiệm thu. Chạy từng lệnh và dán kết quả vào báo cáo việc. Bước 3 của vòng lặp (viết test trước) không áp dụng cho chặng này.
- T-0.1 và T-0.2 chạy trước khi có cổng, nên bỏ bước 5 của vòng lặp (chạy `scripts/check.sh` và `scripts/sim.sh quick`).
- T-0.3 chạy khi `scripts/check.sh` và `scripts/sim.sh` chưa có. Ở bước 5 nó chỉ chạy các lệnh trong Nghiệm thu của mình. Phiên review T-0.3 cũng chạy lại đúng các lệnh đó và ghi kết quả vào dòng "Cổng chạy lại" của báo cáo.
- Với ba việc này, luật R3 áp cho các lệnh trong Nghiệm thu: còn lệnh trượt thì việc chưa xong. Từ T-0.4, vòng lặp chạy đủ bước 5.
- T-0.1 không có commit riêng, vì lúc đó chưa có repo git.
- Commit đầu tiên của repo có message `docs: import handoff package`. Nó chứa gói nguyên trạng cộng `docs/reports/env.md` và phần `docs/STATE.md` mà T-0.1 đã ghi. Commit thứ hai là `T-0.2: …`.

## Việc

### T-0.1 Kiểm môi trường và ghi lại

- **Mục tiêu:** Biết chắc máy đủ điều kiện, và có một bản ghi để đối chiếu về sau.
- **Đọc trước:** mục "Kiểm môi trường" ở trên.
- **Chạm file:** `docs/reports/env.md`.
- **Hợp đồng:**
  - `env.md` là một bảng: lệnh, kết quả nguyên văn, đạt hay không.
  - Các câu hỏi còn mở sau prompt P0 được ghi vào `docs/STATE.md`, mục "Câu hỏi mở".
- **Nghiệm thu:**
  1. Mọi dòng của bảng kiểm môi trường đều có kết quả.
  2. Không dòng nào "không đạt". Nếu có thì việc dừng ở đây.
- **Bất biến liên quan:** không có.
- **Review:** không cần.
- **Phụ thuộc:** không có.

### T-0.2 Khởi tạo repo và workspace

- **Mục tiêu:** Workspace gồm chín crate rỗng, đúng tên và đúng phụ thuộc.
- **Đọc trước:** `architecture.md` mục 2 và 3.
- **Chạm file:** `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `.gitignore`, `crates/*/Cargo.toml`, `crates/*/src/lib.rs`, và `src/main.rs` của ba crate chương trình.
- **Hợp đồng:**
  - `git init`, nhánh `main`. Commit đầu tiên theo mục "Ngoại lệ của chặng 0": gói tài liệu, chưa có code.
  - `Cargo.toml` ở gốc là một workspace không có crate gốc, có `resolver = "2"`.
  - `rust-toolchain.toml` ghim đúng phiên bản stable đang cài (`channel = "<x.y.z>"`), kèm `components = ["rustfmt", "clippy"]`.
  - Crate thư viện: `emberkv-buf`, `emberkv-hash`, `emberkv-core`, `emberkv-proto`, `emberkv-uring`, `emberkv-client`. Crate chương trình: `emberkv-sim`, `emberkv-server`, `emberkv-bench`.
  - Mọi crate có `Cargo.toml` và `src/lib.rs`. Riêng ba crate chương trình có thêm `src/main.rs`.
  - `emberkv-sim` có `src/lib.rs` chứa mọi module (`pub mod …`) và `src/main.rs` chỉ phân tích dòng lệnh rồi gọi vào thư viện. `emberkv-server` và `emberkv-bench` cũng theo dạng đó (lib và main mỏng) để test tích hợp gọi được.
  - Phụ thuộc giữa các crate đúng sơ đồ ở `architecture.md` mục 3. Phần sơ đồ ghi "từ chặng 9" chưa thêm. Chưa thêm thư viện ngoài nào.
  - `crates/emberkv-core/src/lib.rs` có `#![forbid(unsafe_code)]`. `crates/emberkv-server/src/lib.rs` và `crates/emberkv-server/src/main.rs` cũng vậy.
  - `[workspace.lints]` bật `clippy::all` ở mức cảnh báo; mọi crate kế thừa.
  - `[profile.release]` có `debug = true` và `overflow-checks = true`. `[profile.dev]` có `opt-level = 1`: `cargo test` chạy trước mỗi commit, và nhiều test ở chặng 1, 2 tính CRC hàng trăm MB.
  - `.gitignore` có `target/`, `*.dat`, `data/`, `traces/`.
  - `Cargo.lock` được commit.
- **Nghiệm thu:**
  1. `cargo build --workspace` qua, không cảnh báo.
  2. `cargo test --workspace` qua (chưa có test nào).
  3. `cargo fmt --all -- --check` và `cargo clippy --workspace --all-targets -- -D warnings` qua.
  4. `cargo tree -p emberkv-core` không chứa `emberkv-uring`, `emberkv-sim`, `emberkv-proto`.
  5. Sau commit của việc này, `git log --oneline` có đúng hai dòng: `docs: import handoff package`, rồi `T-0.2: …`.
- **Bất biến liên quan:** INV-14.
- **Review:** không cần.
- **Phụ thuộc:** T-0.1.

### T-0.3 Lint cho lõi

- **Mục tiêu:** Máy kiểm luật R4, không dựa vào việc agent tự giác.
- **Đọc trước:** `invariants.md` INV-14.
- **Chạm file:** `scripts/lint-core.sh`.
- **Hợp đồng:**
  - Script bắt đầu bằng `set -euo pipefail` và chạy được từ bất kỳ thư mục nào trong repo.
  - Quét mọi file `.rs` dưới `crates/emberkv-core/src`. Trượt nếu thấy một trong các chuỗi: `std::fs`, `std::net`, `std::thread`, `std::time::Instant`, `std::time::SystemTime`, `HashMap`, `HashSet`, `rand::`, và từ `unsafe` đứng riêng (không tính chuỗi `unsafe_code` trong `#![forbid(unsafe_code)]`).
  - Bỏ qua dòng chú thích bắt đầu bằng `//`.
  - Kiểm thêm: `crates/emberkv-core/Cargo.toml` chỉ phụ thuộc `emberkv-buf` và `emberkv-hash`. Phép kiểm tính cả `[dev-dependencies]` và `[build-dependencies]`.
  - `scripts/lint-core.sh --self-test`: tạo một file tạm trong thư mục tạm của hệ thống cho từng chuỗi cấm, chạy phần quét trên nó, và xác nhận phần quét trượt. In `LINT SELF-TEST OK`.
  - Khi qua, dòng cuối: `LINT OK`.
- **Nghiệm thu:**
  1. `scripts/lint-core.sh` in `LINT OK` trên repo hiện tại.
  2. `scripts/lint-core.sh --self-test` in `LINT SELF-TEST OK`.
  3. Thêm tạm `use std::collections::HashMap;` vào `crates/emberkv-core/src/lib.rs` thì `scripts/lint-core.sh` chạy trực tiếp trượt; bỏ đi thì qua.
- **Bất biến liên quan:** INV-14.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-0.2.

### T-0.4 Script cổng

- **Mục tiêu:** Ba script còn lại của bộ cổng. Cùng `scripts/lint-core.sh` của T-0.3, mọi việc về sau dùng chúng làm cổng.
- **Đọc trước:** `process/PROCESS.md` mục 3; `sim.md` mục 7.
- **Chạm file:** `scripts/check.sh`, `scripts/sim.sh`, `scripts/bench.sh`, `crates/emberkv-sim/regressions.txt`, `crates/emberkv-sim/src/lib.rs`, `crates/emberkv-sim/src/main.rs`.
- **Hợp đồng:**
  - Mọi script bắt đầu bằng `set -euo pipefail` và chạy được từ bất kỳ thư mục nào trong repo.
  - `check.sh` chạy lần lượt: `cargo fmt --all -- --check`; `cargo clippy --workspace --all-targets -- -D warnings`; `cargo test --workspace`; `scripts/lint-core.sh`. Dừng ở lệnh đầu tiên trượt. Dòng cuối khi qua: `CHECK OK`.
  - `sim.sh quick|full` gọi `cargo run --release -p emberkv-sim -- ...`. Hợp đồng đầy đủ của script nằm ở `sim.md` mục 7. Ở chặng 0 chưa có bộ mô phỏng, nên cả `quick` lẫn `full` chỉ chạy `emberkv-sim --regressions`. Dòng cuối khi qua: `SIM OK <tổng số seed đã chạy>`. Phần còn lại của script do T-1.10 viết.
  - Ở chặng 0, `emberkv-sim` chỉ hiểu `--regressions`: đọc `regressions.txt`, bỏ dòng trống và dòng bắt đầu bằng `#`, in dòng cuối `PASS <số seed đã đọc>`, thoát 0. `sim.sh` cộng các số ở các dòng `PASS` thành con số trong dòng `SIM OK`. Phần đọc file nằm trong `src/lib.rs`; `src/main.rs` chỉ phân tích dòng lệnh rồi gọi vào thư viện.
  - `bench.sh <tên>` in `chưa có phép đo nào` và thoát với mã 2. Về sau mỗi phép đo thêm một tên; script chỉ in số đo được, không tự so với ngưỡng.
  - `regressions.txt` có một dòng chú thích mô tả định dạng: `<seed> <kịch bản> # <BUG-n hoặc ghi chú>`.
- **Nghiệm thu:**
  1. `scripts/check.sh` in `CHECK OK`.
  2. Cố ý làm sai định dạng một file thì `check.sh` thoát khác 0; sửa lại thì qua.
  3. `scripts/sim.sh quick` in `SIM OK 0`.
- **Bất biến liên quan:** không có.
- **Review:** không cần.
- **Phụ thuộc:** T-0.3.

### T-0.5 Chạy thử một vòng quy trình

- **Mục tiêu:** Chứng minh vòng lặp việc chạy được từ đầu tới cuối trước khi có code thật.
- **Đọc trước:** `process/PROCESS.md` mục 4.2 và 6.
- **Chạm file:** `README.md`, `docs/bugs/.gitkeep`.
- **Hợp đồng:**
  - Thêm vào `README.md` mục "Chạy cổng": ba lệnh `scripts/check.sh`, `scripts/sim.sh quick`, `scripts/sim.sh full`, mỗi lệnh một dòng giải thích.
  - Tạo `docs/bugs/.gitkeep`. Thư mục `docs/reports/` đã có từ T-0.1.
- **Nghiệm thu:**
  1. `scripts/check.sh` và `scripts/sim.sh quick` qua.
  2. Sau commit của việc này, `git log --oneline` cho thấy mỗi việc T-0.2 đến T-0.5 có đúng một commit mang tiền tố `T-0.x:` (không tính commit review và commit sửa sau review).
  3. Sau commit đó, mọi việc của chặng 0 là `DONE` trong `docs/STATE.md`.
- **Bất biến liên quan:** không có.
- **Review:** không cần.
- **Phụ thuộc:** T-0.4.

## Cổng chặng

- `scripts/check.sh` in `CHECK OK`.
- `scripts/lint-core.sh --self-test` in `LINT SELF-TEST OK`.
- `scripts/sim.sh quick` in `SIM OK 0`.
- Review T-0.3 đạt.

## Rủi ro và điều cần người quyết

- **Tên dự án.** Đã chốt là `emberkv` (D-6). Muốn đổi nữa thì đổi ngay trong chặng này, trước T-0.2.
- **Kernel cũ hơn 6.1.** Trên WSL2 chạy `wsl --update` từ PowerShell rồi mở lại. Vẫn cũ thì dừng và báo.
- **Repo nằm dưới `/mnt/c`.** Chuyển vào thư mục nhà của Linux trước khi làm tiếp.
