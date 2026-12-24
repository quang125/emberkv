# Review T-0.3

- **Commit:** 87c09a4 (`T-0.3: add core lint script with self-test [INV-14]`)
- **Cổng chạy lại:** chặng 0 chưa có `check.sh` và `sim.sh`, nên theo mục "Ngoại lệ của chặng 0" chỉ chạy lại ba lệnh Nghiệm thu. (1) `scripts/lint-core.sh`: qua, in `LINT OK`, thoát 0. (2) `scripts/lint-core.sh --self-test`: qua, in `LINT SELF-TEST OK`, thoát 0. (3) Thêm tạm `use std::collections::HashMap;` vào `crates/emberkv-core/src/lib.rs`: trượt (`lib.rs:8`, `LINT FAILED`, thoát 1). Bỏ dòng đó: qua (`LINT OK`). Sau đó `git status` sạch.
- **Kết luận:** CHẶN

## Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | CHẶN | `scripts/lint-core.sh:17-26`, `:37` | Phần quét mã nguồn chỉ khớp đường dẫn viết liền (`std::time::Instant`, `std::fs`…). Kiểu import gộp, vốn là cách viết Rust bình thường, lọt qua hết. INV-14 cấm *dùng* các mục này và ghi "kiểm bằng: lint", nên lint là chốt duy nhất của bất biến; mục tiêu của việc là "không dựa vào việc agent tự giác". Sửa trong script vẫn khớp Hợp đồng: Hợp đồng nói chuỗi nào bắt buộc phải trượt, không cấm trượt thêm. Hướng sửa: trượt khi thấy riêng chữ `Instant`/`SystemTime` (giống cách đang làm với `HashMap`), và trượt khi thấy `fs`/`net`/`thread`/`time` trong nhóm `std::{…}`, kể cả nhóm viết trên nhiều dòng, hoặc cấm luôn `use std::{`. Thêm các ca này vào `--self-test`. | Thêm từng dòng sau vào cuối `crates/emberkv-core/src/lib.rs` rồi chạy `scripts/lint-core.sh`; ca nào cũng in `LINT OK`, thoát 0: `use std::time::{Duration, Instant};` · `use std::time::{SystemTime, UNIX_EPOCH};` · `use std::{fs, net, thread};` · `use std::{` / `    fs,` / `};` (ba dòng) · `use std::time;` cộng `fn f() { let _ = time::Instant::now(); }` · `use std::time::*;` |
| 2 | CHẶN | `scripts/lint-core.sh:49-77` (khớp tiêu đề ở `:50-56`, khớp key ở `:67`) | Phép kiểm `Cargo.toml` (Hợp đồng bắt buộc có, gồm cả `[dev-dependencies]` và `[build-dependencies]`) là một bộ đọc TOML viết tay bằng awk. Nó bỏ sót nhiều cách viết TOML hợp lệ mà cargo vẫn đọc ra phụ thuộc. (a) Tiêu đề có chú thích ở cuối dòng, như `[dependencies] # core deps`: sau khi bỏ khoảng trắng, tiêu đề không còn khớp `\]$`, nên `in_deps=0` và mọi phụ thuộc bên dưới bị bỏ qua. Cách viết này rất thường gặp. (b) Key dạng chuỗi nguyên văn `'rand' = "0.8"`: regex ở `:67` không cho ký tự `'` đứng đầu. (c) Key có chấm ở gốc file, như `dependencies.rand = "0.8"` đặt trước `[package]`, hoặc dưới `[target.'cfg(unix)']`. Hướng sửa: lấy danh sách phụ thuộc từ chính cargo (`cargo metadata --no-deps --offline --format-version 1`, mục `packages[].dependencies`, có sẵn `name`, `kind`, `target`, `rename`) thay cho awk. Thêm các ca trên vào `--self-test`. | Tạo bản sao bố cục repo trong thư mục tạm (`scripts/lint-core.sh` và `crates/emberkv-core/{Cargo.toml,src/lib.rs}`). Đặt `Cargo.toml` thành `[package]…` rồi lần lượt thêm: `[dependencies] # core deps` + `rand = "0.8"` · `[dev-dependencies] # test only` + `rand = "0.8"` · `[dependencies]` + `'rand' = "0.8"` · dòng đầu file `dependencies.rand = "0.8"` · `[target.'cfg(unix)']` + `dependencies.rand = "0.8"`. Lint in `LINT OK` ở mọi ca. Với cùng các manifest đó, `cargo metadata --no-deps` liệt kê `rand` là phụ thuộc. |
| 3 | NÊN SỬA | `scripts/lint-core.sh:71-75` | Phép kiểm so tên key, không so tên gói thật. Có `package =` thì dưới tên được phép có thể là bất kỳ gói nào. Hướng sửa ở phát hiện 2 (`cargo metadata`: `name` là gói thật, `rename` là tên key) xử lý luôn chỗ này. | `[dependencies]` + `emberkv-buf = { package = "rand", version = "0.8" }`, hoặc `emberkv-hash = { package = "emberkv-uring", path = "../emberkv-uring" }`: lint in `LINT OK`. `cargo metadata` thấy `rand` (rename `emberkv-buf`). |
| 4 | NÊN SỬA | `scripts/lint-core.sh:37-38`, `:49-77`, `:167-169` | Lint "mở" khi thiếu đầu vào: thiếu đầu vào thì vẫn báo qua. `\|\| true` nuốt mã thoát 2 của `grep` khi thư mục không tồn tại. `awk` trên file không tồn tại cho danh sách rỗng, nên kết quả là "không có phụ thuộc cấm". `set -e` không cứu được, vì hai hàm được gọi trong ngữ cảnh `\|\| status=1` nên errexit bị tắt bên trong. Nếu crate bị đổi tên hay dời chỗ, lint sẽ báo `LINT OK` mà không kiểm gì. Hướng sửa: kiểm `[ -d "$CORE_DIR/src" ]`, `[ -f "$CORE_DIR/Cargo.toml" ]`, và phân biệt mã thoát 1 với 2 của grep. | Trong bản sao bố cục: xoá `crates/emberkv-core/Cargo.toml` thì lint in `LINT OK`, thoát 0. Xoá `crates/emberkv-core/src` thì lint in `LINT OK`, thoát 0 (grep chỉ in lỗi ra stderr). |
| 5 | NÊN SỬA | `scripts/lint-core.sh:37` | Có file thuộc crate mà không bị quét. (a) `grep -r` không đi theo symlink bên trong cây thư mục, nên file `.rs` hay thư mục con là symlink thì bị bỏ qua dù cargo vẫn biên dịch. (b) `--include='*.rs'` bỏ qua file đuôi khác được kéo vào bằng `#[path = "io.inc"] mod io;` hoặc `include!("x.inc")`. Hướng sửa: dùng `grep -R`, và quét mọi file dưới `src` (hoặc trượt khi thấy file không phải `.rs` hay symlink trong đó). | `ln -s ../../../outside/io.rs crates/emberkv-core/src/io.rs` (file đích chứa `use std::fs;`) + `mod io;` trong `lib.rs`: `LINT OK`. Tương tự với symlink thư mục `src/sub` và `mod sub;`. Tạo `src/io.inc` chứa `use std::fs;` + `#[path = "io.inc"] mod io;`: `LINT OK`. |
| 6 | GHI CHÚ | `scripts/lint-core.sh:37` | Một byte NUL trong file `.rs` (rustc chấp nhận NUL trong chú thích; đã thử `cargo check` qua) làm GNU grep 3.11 coi file là nhị phân. Thông báo "binary file matches" đi ra stderr, stdout rỗng, nên lint qua. Cần cố tình mới gặp, nhưng chỉ cần thêm `-a` vào grep là sửa được. | `printf '// \0\nuse std::fs;\n' > crates/emberkv-core/src/bin.rs` + `mod bin;`: `LINT OK`. |
| 7 | GHI CHÚ | `scripts/lint-core.sh:17-27` | Lint dựa trên chuỗi nên không bắt được bí danh và khoảng trắng: `use std as s; s::fs::read(..)`, `extern crate std as s;`, `use std :: fs;`. Muốn chặn thì có thể cấm `use std as`, `extern crate`, và bỏ khoảng trắng quanh `::` trước khi khớp. Ghi lại để biết giới hạn; không coi là lỗi của việc. | Thêm từng dòng trên vào `lib.rs`: `LINT OK`. |
| 8 | GHI CHÚ | `docs/invariants.md:49`, `docs/stages/stage-0.md` (T-0.3, Hợp đồng) | Đây là khoảng trống của spec, không phải của code. R4 cấm "I/O, đồng hồ, số ngẫu nhiên, luồng", còn danh sách của INV-14 và của Hợp đồng hẹp hơn: không có `std::io`, `std::env`, `std::process`, `println!`/`eprintln!`, `std::hash::RandomState`/`hash_map::RandomState` (lấy seed ngẫu nhiên từ OS), `std::sync`. Hợp đồng cũng chỉ quét `src`, nên `build.rs` cùng code sinh vào `OUT_DIR` rồi `include!` không được quét. Muốn mở rộng thì cần sửa spec hoặc có `D-n`; tác giả không phải sửa. | `use std::io::Write;` hoặc `use std::hash::RandomState;` trong `lib.rs`: `LINT OK`. |

## Đã kiểm những gì

- Đọc `AGENTS.md`, spec T-0.3 và mục "Ngoại lệ của chặng 0" trong `docs/stages/stage-0.md`, INV-14 trong `docs/invariants.md`, `process/PROCESS.md` mục 5 và `process/PROMPTS.md` P3.
- `git show 87c09a4`: commit chỉ chạm `scripts/lint-core.sh` (file mới, có quyền chạy) và dòng T-0.3 trong `docs/STATE.md` (`REVIEW`). Cả hai đều trong phạm vi. Message đúng tiền tố R7.
- Chạy lại ba lệnh Nghiệm thu (xem "Cổng chạy lại"). Khôi phục `lib.rs` từ bản sao lưu, `git status` sạch.
- Các điểm Hợp đồng đạt:
  - `set -euo pipefail` ở dòng 10, là lệnh đầu tiên sau shebang và chú thích.
  - Chạy đúng từ `crates/emberkv-core/src` và từ `/` (gọi bằng đường dẫn tuyệt đối), nhờ `BASH_SOURCE`.
  - Bỏ qua dòng bắt đầu bằng `//` (kể cả `//!`, `///`, có thụt lề). Code đứng sau `/* */` trên cùng dòng vẫn bị bắt.
  - Từ `unsafe` đứng riêng bị bắt. `#![forbid(unsafe_code)]` và `#[allow(unsafe_code)]` không bị tính.
  - Các dạng chuẩn `[dependencies]`, `[dev-dependencies]`, `[build-dependencies]`, `[target.….dependencies]`, `[dev-dependencies.rand]`, `[dependencies."rand"]` đều bị kiểm đúng.
  - `--self-test` dùng `mktemp -d`, tôn trọng `TMPDIR`, mỗi chuỗi cấm và `unsafe` một file riêng, xác nhận phép quét trượt, có ca sạch và ca manifest, dọn sạch thư mục tạm (đã đếm trước và sau, cả khi đặt `TMPDIR`).
  - Dòng cuối là `LINT OK` / `LINT SELF-TEST OK`. Trượt thì in `LINT FAILED` ra stderr, thoát 1. Tham số lạ thì thoát 2.
- Thử phá bằng đầu vào thật trong bản sao bố cục repo dưới thư mục tạm: 34 ca, kết quả ở bảng trên. Các manifest lọt lint đã được xác nhận bằng `cargo metadata --no-deps --offline`: cargo thấy `rand` là phụ thuộc thật. Riêng byte NUL được xác nhận bằng `cargo check`.
- Kiểm tiêu chí nghiệm thu có thật sự được thử không. Ba lệnh Nghiệm thu đều thật sự chạy và cho kết quả đúng. Tuy vậy `--self-test` chỉ thử chuỗi cấm viết liền trong một chuỗi ký tự, và manifest ở dạng chuẩn, nên không phát hiện được phát hiện 1 và 2.

## Review lại lần 2

- **Commit:** `722abd2` (`T-0.3: fix review: catch grouped imports, read deps from cargo metadata`)
- **Cổng chạy lại:** Cả ba bước Nghiệm thu đều đạt theo ngoại lệ chặng 0. (1) `scripts/lint-core.sh` trên worktree in `LINT OK`, thoát 0. (2) `scripts/lint-core.sh --self-test` in `LINT SELF-TEST OK`, thoát 0. (3) Trên bản chép trong `/tmp`, thêm `use std::collections::HashMap;` vào `crates/emberkv-core/src/lib.rs` thì lint in `LINT FAILED`, thoát 1. Bỏ dòng đó thì lint in `LINT OK`, thoát 0.
- **Kết luận:** CHẶN

### Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | CHẶN | `scripts/lint-core.sh:38–45` | Import gộp có nhánh lồng hoặc dấu `*` vẫn cho phép dùng các mục bị cấm theo INV-14. | Thêm từng ca vào `lib.rs`: `use std::{fs::{read}};` rồi gọi `read(".")`, hoặc `use std::{time::*};` rồi gọi `UNIX_EPOCH.elapsed()`. Cả hai ca đều qua `cargo check --offline -p emberkv-core` và in `LINT OK`. |
| 2 | CHẶN | `scripts/lint-core.sh:32`, `:38–45`, `:69` | Bí danh nhóm, định danh thô và chú thích giữa các token vẫn làm cách dùng `std::fs` lọt qua. | Thử riêng `use std::{self as s};` rồi gọi `s::fs::read(".")`, `use std::r#fs;`, hoặc `use std::/* module */fs;`. Cả ba ca đều qua Cargo và lint. |
| 3 | CHẶN | `scripts/lint-core.sh:34–35`, `:66–75` | Tách dòng trong `#[path]` hoặc `include!` đưa được mã bị cấm từ ngoài `src` vào crate. | Tạo `outside/moved.rs` ở gốc bản chép, chứa `pub fn probe() { let _ = std::fs::read("."); }`. Trong `lib.rs`, viết `include` trên một dòng và `!("../../../outside/moved.rs");` trên dòng kế. Cả Cargo và lint đều qua. Đặt `#[` trên một dòng rồi `path = "../../../outside/moved.rs"] mod moved;` trên dòng kế cũng cho cùng kết quả. |
| 4 | CHẶN | `scripts/lint-core.sh:27–28` | Hợp đồng yêu cầu trượt khi thấy chuỗi `HashMap` hoặc `HashSet`. Regex mới chỉ bắt hai chuỗi này khi chúng đứng riêng. | Thêm `pub type CoreHashMapWrapper = u32;` hoặc `pub type CoreHashSetWrapper = u32;` vào `lib.rs`. Lint in `LINT OK` ở cả hai ca. |
| 5 | CHẶN | `scripts/lint-core.sh:109–114` | Phép kiểm chỉ so tên gói và phần cuối đường dẫn, nên chấp nhận gói trùng tên nằm ngoài workspace. | Tạo gói `emberkv-buf` phiên bản `0.2.0` ở `shadow/emberkv-buf` bên cạnh bản chép repo, rồi đổi đường dẫn phụ thuộc thành `../../../shadow/emberkv-buf`. Lint in `LINT OK` và `cargo check --offline -p emberkv-core` dùng gói bên ngoài workspace. |
| 6 | NÊN SỬA | `scripts/lint-core.sh:50–55`, `:67–69`, `:258` | Lỗi đọc nguồn được in ra nhưng mã thoát của phép quét bị bỏ qua. | Tạo `src/unreadable.rs` chứa `unsafe fn probe() {}` rồi đặt quyền `000`. Khi chạy bằng tài khoản không có quyền đọc file, grep báo `Permission denied` và mã 2, còn lint in `LINT OK`, thoát 0. Symlink trỏ tới file không tồn tại cũng cho kết quả tương tự. |
| 7 | NÊN SỬA | `scripts/lint-core.sh:29`, `:35`, `:45` | Các mẫu mới chặn cả mã lõi hợp lệ. | Thêm riêng `pub const EXAMPLE: &str = "include!";`, `pub type Instant = u64;`, hoặc `use std::fmt::*;` vào `lib.rs`. Cả ba ca đều qua Cargo và bị lint từ chối. |
| 8 | NÊN SỬA | `scripts/lint-core.sh:90–99` | Script trộn stderr của `cargo metadata` vào JSON, nên một cảnh báo của Cargo có thể làm lint trượt dù manifest hợp lệ. | Tạo hai file rỗng `.cargo/config` và `.cargo/config.toml` trong `crates/emberkv-core` trên bản chép. Chạy lint từ thư mục crate. Cargo thoát 0 và xuất JSON hợp lệ trên stdout, nhưng cảnh báo trên stderr làm lint báo `JSONDecodeError` và thoát 1. |

### Đã kiểm những gì

- Dùng `git show` soát commit sửa duy nhất trong phạm vi `d65b12e..HEAD`. Mọi đầu vào thử nghiệm đặt trong `/tmp`; worktree sạch sau khi kiểm tra.
- Chạy lại đúng các ca của năm phát hiện CHẶN và NÊN SỬA lần 1. Cả sáu ca import cũ, năm cách khai báo TOML, hai ca đổi tên gói, hai ca thiếu đầu vào, symlink file và thư mục, cùng ca `#[path]` tới `.inc` đều trượt như yêu cầu. Ca `include!` tới `.inc` và ca byte NUL của lần 1 cũng trượt.
- Xác nhận `set -euo pipefail` là lệnh đầu tiên sau phần chú thích. Lint chạy được từ thư mục gốc, từ `crates/emberkv-core/src` và từ `/` khi gọi bằng đường dẫn tuyệt đối. Dòng `//`, `//!` và `///` được bỏ qua. Từ `unsafe` đứng riêng bị chặn và `#![forbid(unsafe_code)]` qua.
- Kiểm dependency thường, dev, build và theo target bằng `cargo metadata`. Kiểm `--self-test` tạo bộ file thử riêng trong thư mục tạm do `TMPDIR` chỉ định và dọn sạch sau khi chạy. Hai chế độ in đúng dòng cuối theo Hợp đồng.
- Biến tên `fs` hoặc `fs_count` và `use std::{fmt, cmp};` đều qua lint và Cargo. Các trường hợp báo nhầm và bỏ lọt đã xác nhận nằm trong bảng.

### Chưa kiểm được

Không có mục nào trong phạm vi review được giao còn chờ kiểm tra.## Review lại lần 3

- **Commit:** `c0cf14d` (`T-0.3: fix review: token-based scan of use trees and std paths`), commit duy nhất trong `a978975..HEAD`.
- **Cổng chạy lại:** Đạt cả ba bước Nghiệm thu theo ngoại lệ chặng 0. `scripts/lint-core.sh` in `LINT OK`, mã 0. `scripts/lint-core.sh --self-test` in `LINT SELF-TEST OK`, mã 0. Trên bản sao trong `/tmp`, thêm `use std::collections::HashMap;` vào `crates/emberkv-core/src/lib.rs` thì lint in `LINT FAILED`, mã 1. Bỏ dòng đó thì lint in `LINT OK`, mã 0.
- **Kết luận:** CHẶN

### Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | CHẶN | [scripts/lint-core.sh:246](scripts/lint-core.sh:246) | `cfg_attr` có thể đặt `path` để biên dịch mô-đun ngoài cây `src` mà lint không quét. | Tạo `crates/emberkv-core/platform.rs` chứa `pub fn probe() { let _ = std::fs::read("."); }`. Thêm `#[cfg_attr(unix, path = "../platform.rs")] mod platform;` và `pub use platform::probe;` vào `lib.rs`. Trên Unix, Cargo qua và lint in `LINT OK`. |
| 2 | CHẶN | [scripts/lint-core.sh:255](scripts/lint-core.sh:255) | Sau `return`, phép nhận diện coi `::std` là phần nối của token trước và bỏ qua đường dẫn tuyệt đối. | Thêm `pub fn probe() -> bool { return ::std::time::UNIX_EPOCH.elapsed().is_ok(); }` vào `lib.rs`. Ca `return ::std::r#fs::metadata(".").is_ok();` trong cùng thân hàm cũng lọt. Cả hai ca đều qua Cargo và lint in `LINT OK`. |
| 3 | CHẶN | [scripts/lint-core.sh:217](scripts/lint-core.sh:217) | Tái xuất `std` dưới tên gốc cho phép truy cập mục bị cấm qua `crate::std`. Phép kiểm bỏ qua cây `use` có đoạn đầu là `crate`. | Thêm `pub use std;`, `use crate::std::time::{Duration, Instant};` và `pub fn probe() -> Duration { Instant::now().elapsed() }` vào `lib.rs`. Cargo qua và lint in `LINT OK`. |
| 4 | NÊN SỬA | [scripts/lint-core.sh:185](scripts/lint-core.sh:185) | Vòng lặp đọc nhóm `use` có thể lặp mãi khi gặp token mà `tree()` trả về mà chưa tiêu thụ. Định danh thô `r#use` cũng bị nhận thành từ khóa `use`. | Thêm `pub struct r#use { pub size: usize }` vào `lib.rs`. Cargo qua, còn lint vẫn chạy sau 2 giây và bị dừng do hết thời gian. Macro hợp lệ chứa `use std::{$name};` cho cùng kết quả khi gọi với `fmt`. |
| 5 | NÊN SỬA | [scripts/lint-core.sh:52](scripts/lint-core.sh:52) | Lượt token cấm cả `std::time::Duration`, kiểu biểu diễn khoảng thời gian có thể dùng trong lõi mà không đọc đồng hồ. | Thêm `use std::time::Duration;` và `pub const TICK: Duration = Duration::from_millis(1);`. Cargo qua, lint báo `path through std::time` và thoát 1. |
| 6 | NÊN SỬA | [scripts/lint-core.sh:50](scripts/lint-core.sh:50) | Regex dùng ranh giới ASCII nên báo nhầm `unsafe` đứng riêng trong định danh Unicode hợp lệ. | Thêm `pub fn probe() -> usize { let unsafeé = 1; unsafeé }`. Cargo qua, lint báo `forbidden string unsafe` và thoát 1. |
| 7 | GHI CHÚ | [scripts/lint-core.sh:236](scripts/lint-core.sh:236) | Macro cố ý ghép đường dẫn từ các đối số có thể tạo lời gọi mà phép quét văn bản không thấy. | Định nghĩa `macro_rules! io_path { ($lib:ident, $module:ident) => { $lib::$module::read(".").is_ok() }; }` rồi gọi `io_path!(std, fs)` trong một hàm trả về `bool`. Cargo qua và lint in `LINT OK`. |

### Đã kiểm những gì

- Dùng `git show` soát `c0cf14d`. Chạy lại đúng các ca CHẶN và NÊN SỬA trong hai báo cáo trước. Tất cả ca tái hiện cũ cho kết quả mong đợi, gồm import lồng và glob, định danh thô, `#[path]` và `include!` tách dòng, TOML có chú thích hoặc khóa dạng chuỗi và khóa có dấu chấm, gói đổi tên hoặc trùng tên ngoài workspace, đầu vào bị thiếu, symlink và file không đọc được. Ba ca báo nhầm cũ đều qua. Cảnh báo từ Cargo không còn làm hỏng JSON.
- Xác nhận `set -euo pipefail` là lệnh đầu tiên sau phần chú thích. Lint chạy từ gốc repo, từ `crates/emberkv-core/src` và từ `/` bằng đường dẫn tuyệt đối. Manifest được kiểm cả dependency thường, dev, build và theo target.
- Dòng bắt đầu bằng `//`, kể cả dòng thụt lề và doc comment, được bỏ qua. `unsafe` đứng riêng bị bắt. `#![forbid(unsafe_code)]`, biến `fs` và `fs_count`, chuỗi `"include!"` và `use std::{fmt, cmp};` đều qua. Chuỗi cấm trong literal hoặc chú thích khối vẫn bị bắt theo Hợp đồng.
- Xác nhận self-test tạo file riêng cho từng mẫu cấm dưới `TMPDIR`, dọn sạch sau khi chạy và in đúng dòng cuối. Các ca Rust mới trong bảng được đối chiếu bằng `cargo check --offline -p emberkv-core`. Mọi thay đổi thử nghiệm nằm trong `/tmp`. `git status` của worktree sạch.

### Chưa kiểm được

Đã kiểm đủ ba bước Nghiệm thu và các ca tái hiện được giao. Phần khảo sát mã sinh chỉ thử một ca `macro_rules!`.## Review lại lần 4

- **Commit:** `6393b5d` (`T-0.3: fix review: stricter std, attribute and use-tree rules`). Phạm vi `c0cf14d..HEAD` còn có `d2d1baf`, commit ghi báo cáo lần 3.
- **Cổng chạy lại:** Đạt cả ba bước Nghiệm thu theo ngoại lệ chặng 0. `scripts/lint-core.sh` in `LINT OK`, mã 0. `scripts/lint-core.sh --self-test` in `LINT SELF-TEST OK`, mã 0. Trên bản sao trong `/tmp`, thêm `use std::collections::HashMap;` vào `lib.rs` thì lint in `LINT FAILED`, mã 1. Bỏ dòng đó thì lint in `LINT OK`, mã 0.
- **Kết luận:** **CHẶN**

### Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | CHẶN | [scripts/lint-core.sh:279](scripts/lint-core.sh:279) | API thông thường của `Path` cho phép gọi phương thức của `std::fs::DirEntry` và `std::time::SystemTime` qua kiểu suy luận. Lõi có thể đọc thư mục, metadata và đồng hồ hệ thống trong khi lint vẫn báo đạt. | Thêm hàm nhận `path: &std::path::Path`. Trong thân hàm, viết `let entry = path.read_dir().unwrap().next().unwrap().unwrap();` rồi trả về `entry.metadata().unwrap().modified().unwrap().elapsed().is_ok()`. Cargo qua, lint in `LINT OK`. |
| 2 | CHẶN | [scripts/lint-core.sh:127](scripts/lint-core.sh:127) | Bộ tách token bỏ sót escape `\xNN` trong literal `char`. Với dấu phẩy viết sát hai literal, nó đọc nhầm dấu `"` của literal thứ hai thành đầu chuỗi và bỏ qua câu `use` ở dòng sau. | Thêm `pub const CONTROLS: [char; 2] = ['\x1b','"'];`, dòng kế là `use std::{fs};`, rồi `pub fn probe(path: &str) -> bool { fs::metadata(path).is_ok() }`. Cargo qua, lint in `LINT OK`. Thêm một khoảng trắng sau dấu phẩy thì lint bắt được import. |
| 3 | NÊN SỬA | [scripts/lint-core.sh:279](scripts/lint-core.sh:279) | Phép kiểm đường dẫn trực tiếp từ chối import nhóm chỉ chứa `Duration`, dù `Duration` được phép và cây `use` đã nhận ra kiểu này. | Thêm `use std::time::{Duration};` hoặc `use std::time::{Duration as Tick};`. Cả hai qua Cargo, nhưng lint báo `path through std::time` và thoát 1. |
| 4 | NÊN SỬA | [scripts/lint-core.sh:55](scripts/lint-core.sh:55), [scripts/lint-core.sh:65](scripts/lint-core.sh:65) | Ca `unsafeé` của lần 3 đã qua. Cả hai lượt vẫn nhận nhầm `unsafe` đứng riêng khi định danh hợp lệ dùng dấu kết hợp Unicode. | Thêm `pub fn probe() -> usize { let unsafé = 1; unsafé }`, với U+0301 ngay sau chữ `e` ở cả hai chỗ. Cargo qua, lint thoát 1 và báo lỗi ở cả hai lượt. |
| 5 | NÊN SỬA | [scripts/lint-core.sh:272](scripts/lint-core.sh:272) | Phép kiểm `path` trong thuộc tính cũng từ chối cờ cấu hình hợp lệ tên `path`. | Thêm `#[cfg(path)] pub fn probe() {}`. Cargo qua, lint báo `` `path` inside an attribute `` và thoát 1. |
| 6 | GHI CHÚ | [scripts/lint-core.sh:97](scripts/lint-core.sh:97) | Rust nhận U+200E và U+200F là khoảng trắng giữa token. Bộ tách token bỏ lọt đường dẫn khi có một trong hai ký tự điều hướng vô hình này xen giữa. | Chèn U+200E hoặc U+200F ngay sau `::` trong `use std::fs;`. Cả hai ca qua Cargo và lint. |
| 7 | GHI CHÚ | [scripts/lint-core.sh:259](scripts/lint-core.sh:259) | `include!` qua bí danh hoặc định danh thô vẫn có thể nạp mã ngoài `src`. Ca `macro_rules!` ghép đường dẫn của lần 3 cũng vẫn lọt. | Đặt `platform.rs` cạnh `Cargo.toml` của crate, với `pub fn probe() { let _ = std::fs::read("."); }`. Trong `lib.rs`, thử `use std::include as include_platform;` rồi `include_platform!("../platform.rs");`, hoặc thử `r#include!("../platform.rs");`. Cả hai ca qua Cargo và lint. |

### Đã kiểm những gì

- Dùng `git show` soát hai commit trong phạm vi được giao. Chạy lại từng ca **CHẶN** và **NÊN SỬA** của ba lần trước. Các ca tái hiện cũ đều cho kết quả mong đợi, gồm import lồng và bí danh, `cfg_attr`, đường dẫn tuyệt đối sau `return`, các dạng khai báo dependency, gói trùng tên ngoài workspace, symlink hỏng, file không đọc được và cảnh báo từ Cargo.
- Kiểm `set -euo pipefail` là lệnh đầu tiên sau phần chú thích. Lint chạy từ gốc repo, từ `crates/emberkv-core/src` và từ `/` qua đường dẫn tuyệt đối. Dòng bắt đầu bằng `//` được bỏ qua. `unsafe` đứng riêng bị bắt, `#![forbid(unsafe_code)]` qua, còn chuỗi cấm trong literal hoặc chú thích khối bị bắt theo Hợp đồng.
- Kiểm dependency thường, dev, build và theo target. Quan sát self-test tạo chín file riêng cho chín mẫu cấm trong `TMPDIR`, dọn sạch thư mục tạm và in đúng dòng cuối.
- Biến `fs`, `fs_count`, chuỗi `"include!"` và `use std::{fmt, cmp};` đều qua. Cụm `std :: fs` trỏ tới mô-đun tự đặt tên `std` bị từ chối theo quyết định của người điều phối. Mọi chỉnh sửa thử nghiệm nằm trong `/tmp`. `git status --porcelain=v1` của worktree rỗng.

### Chưa kiểm được

Đã kiểm đủ ba bước Nghiệm thu và các ca tái hiện được giao. Phần khảo sát mã sinh giới hạn ở `macro_rules!` và `include!`.## Review lại lần 5

- **Commit:** `3b8ca67` (`T-0.3: fix review: forbid std path/env/process/os, fix char escapes`). Phạm vi `6393b5d..HEAD` còn có `97fa663` (D-21) và `d00d455` (báo cáo lần 4).
- **Cổng chạy lại:** Đạt cả ba bước Nghiệm thu theo ngoại lệ chặng 0. `scripts/lint-core.sh` in `LINT OK`, mã 0. `scripts/lint-core.sh --self-test` in `LINT SELF-TEST OK`, mã 0. Trên bản chép trong `/tmp`, thêm `use std::collections::HashMap;` vào `lib.rs` làm lint in `LINT FAILED`, mã 1. Bỏ dòng đó thì lint in `LINT OK`, mã 0.
- **Kết luận:** **CHẶN**

### Phát hiện

| # | Mức | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | **CHẶN** | `scripts/lint-core.sh:263–268, :297` | Lint nhận nhầm `use<>` trong kiểu trả về `impl Trait` thành câu lệnh import. Lượt quét đường dẫn bỏ qua các token từ đó đến dấu `;` đầu tiên hoặc hết file, nên bỏ lọt đường dẫn `std::time` viết trực tiếp trong thân hàm. | Thêm `pub fn probe() -> impl std::fmt::Debug + use<> { std::time::UNIX_EPOCH.elapsed() }` vào `lib.rs`. `cargo check --offline -p emberkv-core` qua và lint in `LINT OK`. Chỉ bỏ `+ use<>` thì Cargo vẫn qua, còn lint báo `path through std::time` và thoát 1. |
| 2 | NÊN SỬA | `scripts/lint-core.sh:251–252` | Phép kiểm import của `include!` cũng chặn hàm thuần có tên `include`. | Thêm `mod local { pub fn include() -> bool { true } } use local::include; pub fn probe() -> bool { include() }`. Cargo qua, lint báo `use of an include macro` và thoát 1. |
| 3 | NÊN SỬA | `scripts/lint-core.sh:58` | Ca dấu kết hợp U+0301 của lần 4 đã qua. Lượt chuỗi vẫn báo nhầm `unsafe` đứng riêng với dấu kết hợp hợp lệ ngoài các dải được liệt kê, chẳng hạn U+093F. | Thêm `pub fn probe() -> usize { let unsafeि = 1; unsafeि }`. Cargo qua, lint báo `forbidden string unsafe` và thoát 1. |
| 4 | GHI CHÚ | `scripts/lint-core.sh:26–28` | Ca `macro_rules!` ghép đường dẫn của lần 3 vẫn lọt, thuộc giới hạn đã ghi trong D-21. | Chạy lại `io_path!(std, fs)` với macro ghép hai đối số thành đường dẫn gọi `read(".")`. Cargo qua và lint in `LINT OK`. |

### Đã kiểm những gì

- Đọc INV-14, D-21 và ba commit trong phạm vi bằng `git show`. Chạy lại từng ca **CHẶN** và **NÊN SỬA** của lần 1–4. Các ca cũ đều cho kết quả mong đợi, gồm import lồng và bí danh, nạp mã ngoài `src`, khai báo phụ thuộc qua TOML, gói giả trùng tên, đầu vào thiếu hoặc không đọc được, symlink hỏng và cảnh báo từ Cargo.
- Xác nhận riêng cả hai ca CHẶN lần 4. Chuỗi gọi qua `std::path::Path` và ca literal `'\x1b'` đứng sát literal `'"'` đều bị chặn. Import nhóm chỉ chứa `Duration`, định danh có U+0301 và `#[cfg(path)]` đều qua.
- Kiểm `set -euo pipefail` là lệnh đầu tiên sau chú thích. Script chạy từ gốc repo, từ `crates/emberkv-core/src` và từ `/` qua đường dẫn tuyệt đối. Dòng bắt đầu bằng `//` được bỏ qua, `unsafe` đứng riêng bị chặn và `#![forbid(unsafe_code)]` qua. Chuỗi cấm trong literal hoặc chú thích khối vẫn bị chặn theo Hợp đồng. Biến `fs`, `fs_count`, chuỗi `"include!"` và `use std::{fmt, cmp};` đều qua.
- Kiểm manifest với phụ thuộc thường, dev, build và theo target. Theo dõi self-test tạo file riêng cho chín mẫu cấm của Hợp đồng dưới `TMPDIR`, dọn sạch thư mục tạm và in đúng dòng cuối. Mọi thay đổi thử nghiệm nằm trong `/tmp`. Worktree sạch sau khi kiểm tra.

### Chưa kiểm được

Chưa khảo sát proc-macro hoặc mã sinh từ build script.## Review lại lần 6

- **Commit:** `0c59102` (`T-0.3: fix review: use declarations only at item position`). Đã xem bằng `git show` cả commit này và `a169292`, commit ghi báo cáo lần 5.
- **Cổng chạy lại:** Cả ba bước Nghiệm thu đều đạt theo ngoại lệ chặng 0. `scripts/lint-core.sh` in `LINT OK`, mã 0. `scripts/lint-core.sh --self-test` in `LINT SELF-TEST OK`, mã 0. Trên bản sao trong `/tmp`, thêm `use std::collections::HashMap;` vào `crates/emberkv-core/src/lib.rs` làm lint in `LINT FAILED`, mã 1. Bỏ dòng đó thì lint in `LINT OK`, mã 0.
- **Kết luận:** **CHẶN**. Hai hồi quy cho phép mã dùng `std::fs` qua cả Cargo lẫn lint. Cả hai đều bị lint ở `3b8ca67` chặn.

### Phát hiện

| # | Mức | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | CHẶN | [scripts/lint-core.sh:277](scripts/lint-core.sh:277) | BOM UTF-8 ở đầu tệp khiến lint bỏ qua câu `use` đầu tiên. Cây import `std::{fs}` vì thế thoát cả hai lượt quét. | Tạo `src/other.rs` bắt đầu bằng BOM UTF-8 (`EF BB BF`), tiếp theo là `use std::{fs};` và `pub fn probe() -> bool { fs::metadata(".").is_ok() }`. Thêm `mod other; pub use other::probe;` vào `lib.rs`. `cargo check --offline -p emberkv-core` qua và lint in `LINT OK`. Bỏ BOM thì lint trượt. Thay BOM bằng dòng shebang `#!/usr/bin/env rust-script` cũng tái hiện lỗi. |
| 2 | CHẶN | [scripts/lint-core.sh:264](scripts/lint-core.sh:264) | Rust cho phép import macro dựng sẵn `include` bằng tên trần. Kiểm tra mới chỉ nhận import có tiền tố `std`, `core` hoặc `alloc`, nên bí danh có thể nạp cả tệp ngoài `src` theo cách D-21 yêu cầu chặn. | Tạo `platform.rs` cạnh `Cargo.toml` của crate, chứa `pub fn probe() -> bool { std::fs::metadata(".").is_ok() }`. Thêm `use include as load;` và `load!("../platform.rs");` vào `lib.rs`. Cargo qua và lint in `LINT OK`. Đổi import thành `use std::include as load;` thì lint trượt. |
| 3 | GHI CHÚ | [scripts/lint-core.sh:26](scripts/lint-core.sh:26) | Macro ghép các đối số thành đường dẫn vẫn lọt, đúng giới hạn đã ghi trong D-21. | Chạy lại ca `io_path!(std, fs)` ở lần 3, trong đó macro ghép hai đối số để gọi `read(".")`. Cargo qua và lint in `LINT OK`. |

### Đã kiểm những gì

- Chạy lại từng ca **CHẶN** và **NÊN SỬA** của lần 1–5. Các ca cũ đều cho kết quả mong đợi, gồm import lồng và glob, `#[path]` và `include!` tách dòng, `cfg_attr`, đường dẫn tuyệt đối sau `return`, literal `char`, `use<>`, hàm thuần tên `include` và các định danh Unicode đã báo.
- Kiểm phụ thuộc thường, dev, build và theo target, gồm các dạng TOML có chú thích hoặc khóa có dấu chấm, gói đổi tên và gói trùng tên ngoài workspace. Đầu vào thiếu, symlink hỏng và file quyền `000` đều làm lint trượt. Cảnh báo Cargo vẫn cho phép lint đọc kết quả metadata.
- Xác nhận `set -euo pipefail` là lệnh đầu tiên sau chú thích. Lint chạy từ gốc repo, thư mục `crates/emberkv-core/src` và `/` qua đường dẫn tuyệt đối. Dòng bắt đầu bằng `//` được bỏ qua. Từ `unsafe` đứng riêng bị chặn, `unsafe_code` qua, và chuỗi cấm trong literal hoặc chú thích khối vẫn bị chặn theo Hợp đồng.
- Xác nhận `Duration`, biến `fs` và `fs_count`, chuỗi `"include!"` và `use std::{fmt, cmp};` đều qua. Mô-đun tự đặt tên `std` có đường dẫn `std :: fs` bị chặn theo quyết định của người điều phối.
- Theo dõi self-test tạo file riêng cho từng mẫu cấm dưới `TMPDIR`, in đúng dòng cuối và dọn thư mục tạm. Mọi chỉnh sửa thử nghiệm nằm trong `/tmp`. Worktree sạch sau khi kiểm.

### Chưa kiểm được

Chưa khảo sát mã sinh từ proc-macro hoặc build script.## Review lại lần 7

- **Commit:** `2a99da2` (`T-0.3: fix review: BOM, shebang and bare include imports`). Đã xem bằng `git show` cả hai commit trong `0c59102..HEAD`, gồm `4aff605` ghi báo cáo lần 6.
- **Cổng chạy lại:** Đạt cả ba bước Nghiệm thu theo ngoại lệ chặng 0. Trên worktree, `scripts/lint-core.sh` in `LINT OK`, mã 0, và `scripts/lint-core.sh --self-test` in `LINT SELF-TEST OK`, mã 0. Trên bản sao trong `/tmp`, thêm `use std::collections::HashMap;` vào `crates/emberkv-core/src/lib.rs` làm lint in `LINT FAILED`, mã 1. Bỏ dòng đó thì lint in `LINT OK`, mã 0.
- **Kết luận:** **CHẶN**. Hai hồi quy bỏ lọt đường dẫn bị cấm viết trực tiếp trong Rust. Một cách đặt bí danh cho `include!` vẫn nạp được mã ngoài `src`.

### Phát hiện

| # | Mức | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | CHẶN | [scripts/lint-core.sh:152](scripts/lint-core.sh:152), [dòng 288](scripts/lint-core.sh:288) | Bộ tách token đọc lifetime thô `'r#use` thành nhiều token, trong đó có `use`. Lint coi phần còn lại tới dấu `;` là câu import và bỏ qua phép kiểm đường dẫn trực tiếp. | Thêm `pub fn probe<'r#use>(_x: &'r#use u8) -> bool { std::time::UNIX_EPOCH.elapsed().is_ok() }` vào `lib.rs`. Cargo qua và lint in `LINT OK`. Đổi lifetime thành `'a` thì lint trượt. Cùng ca `'r#use` bị lint ở `0c59102` chặn. |
| 2 | CHẶN | [scripts/lint-core.sh:363](scripts/lint-core.sh:363) | Lint nhầm thuộc tính cấp crate có khoảng trắng giữa `#!` và `[` với shebang, rồi bỏ cả dòng khỏi lượt quét token. | Đặt `#! [allow(unused_imports)] use std::{fs};` ở dòng đầu `lib.rs`, tiếp theo là `pub fn probe() -> bool { fs::metadata(".").is_ok() }`. Cargo qua và lint in `LINT OK`. Viết sát `#![` hoặc chạy lint ở `0c59102` thì trượt. |
| 3 | CHẶN | [scripts/lint-core.sh:264](scripts/lint-core.sh:264) | Phép kiểm bỏ lọt `include!` khi import macro qua bí danh của prelude. D-21 yêu cầu chặn dạng nạp mã này. | Tạo `platform.rs` cạnh `Cargo.toml` của crate, chứa `pub fn probe() -> bool { std::fs::metadata(".").is_ok() }`. Trong `lib.rs`, thêm `use std::prelude::v1 as prelude;`, `use prelude::include as load;` và `load!("../platform.rs");`. Cargo qua và lint in `LINT OK`. Dùng `use std::include as load;` thì lint trượt. |
| 4 | NÊN SỬA | [scripts/lint-core.sh:264](scripts/lint-core.sh:264) | Quy tắc mới cũng chặn việc tái xuất một hàm thuần tên `include`. | Thêm `pub fn include() -> bool { true }` và `pub use include as check;` vào `lib.rs`. Cargo qua, lint báo `use of an include macro` và thoát 1. |
| 5 | NÊN SỬA | [scripts/lint-core.sh:354](scripts/lint-core.sh:354) | Lượt quét chuỗi giữ BOM nên không nhận ra chú thích `//` ngay đầu tệp. | Đặt BOM UTF-8 trước dòng đầu `// Ví dụ: std::fs`. Cargo qua, lint báo `forbidden string std::fs`. Bỏ BOM thì lint qua. |
| 6 | NÊN SỬA | [scripts/lint-core.sh:511](scripts/lint-core.sh:511) | Hai ca self-test mới đặt BOM và shebang sau `fn g() {}`, nên không kiểm được nhánh xử lý chúng ở đầu tệp. | Theo dõi nội dung các tệp tạm khi chạy `--self-test`. Cả `case53/lib.rs` và `case54/lib.rs` đều bắt đầu bằng `fn g() {}`. |
| 7 | GHI CHÚ | [scripts/lint-core.sh:26](scripts/lint-core.sh:26) | Các giới hạn đã nêu trong D-21 vẫn tái hiện được. | Ca `io_path!(std, fs)` của lần 3 và hàm gọi `std::io::stdin().read_line(buf)` qua kiểu `Stdin` suy luận đều qua Cargo và lint. |

### Đã kiểm những gì

- Chạy lại từng ca **CHẶN** và **NÊN SỬA** của lần 1–6. Các ca cũ đều cho kết quả mong đợi, gồm BOM và shebang thực sự ở đầu tệp, bí danh `include` tên trần, cây `use`, literal `char`, `use<>`, các ca Unicode, symlink và tệp quyền `000`.
- Kiểm `set -euo pipefail`, chạy lint từ thư mục gốc, từ `crates/emberkv-core/src` và từ `/` bằng đường dẫn tuyệt đối. Kiểm việc bỏ dòng chú thích `//`, nhận diện `unsafe` đứng riêng, cho qua `unsafe_code` và chặn chuỗi cấm trong literal hoặc chú thích khối theo Hợp đồng.
- Xác nhận `Duration`, biến `fs` và `fs_count`, chuỗi `"include!"` và `use std::{fmt, cmp};` đều qua. Cụm `std :: fs` trỏ tới mô-đun tự đặt tên `std` bị chặn theo quyết định của người điều phối.
- Kiểm phụ thuộc thường, dev, build và theo target, gồm các cách viết TOML đã báo, đổi tên gói, gói trùng tên ngoài workspace và cảnh báo từ Cargo. Xác nhận self-test tạo tệp riêng cho chín mẫu cấm dưới `TMPDIR`, in đúng dòng cuối và dọn sạch thư mục tạm.
- Mọi chỉnh sửa thử nghiệm nằm trong `/tmp`. `git status --porcelain=v1` của worktree rỗng sau khi kiểm.

### Chưa kiểm được

Chưa khảo sát mã sinh từ proc-macro hoặc build script.
## Review lại lần 8

- **Commit:** `52d9076` (`T-0.3: fix review: allowlist of pure std modules, ban the include ident`)
- **Kết luận:** CHẶN (phiên GPT bị dừng giữa chừng, không có báo cáo đầy đủ)

### Phát hiện

| # | Mức | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | CHẶN | `scripts/lint-core.sh` (nhận diện shebang) | Thuộc tính cấp crate viết `#! /* chú thích */ [..]` bị nhận nhầm là shebang và dòng đầu bị bỏ khỏi lượt quét token, nên `use std::{fs};` trên dòng đó lọt. | Dòng đầu `lib.rs`: `#! /* crate config */ [forbid(unsafe_code)] use std::{fs};`, rồi một hàm gọi `fs::read_to_string`. Cargo qua, lint in `LINT OK`. Bỏ chú thích thì lint trượt. |

### Ghi chú của người điều phối

Phiên Codex (GPT) dừng với lỗi bộ lọc an ninh của nhà cung cấp ("flagged for possible cybersecurity risk") sau khi đã ghi lại ca trên trong log `~/code/gpt-logs/review-T-0.3/review-8.log`; bảng trên chép từ log đó. Các review sau của T-0.3 do agent con Claude ngữ cảnh mới làm.
