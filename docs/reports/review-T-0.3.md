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

## Review lại lần 9

- **Commit:** `d0cd0a5` (`T-0.3: fix review: skip comments after #! when telling a shebang`). Phạm vi `52d9076..HEAD` có hai commit: `dd87080` (báo cáo lần 8) và `d0cd0a5`. Đã xem cả hai bằng `git show`. `d0cd0a5` chỉ chạm `scripts/lint-core.sh` (thêm hàm `after_trivia` và hai ca self-test) và dòng T-0.3 trong `docs/STATE.md`. Cả hai file đều trong phạm vi. Tiền tố commit đúng R7.
- **Cổng chạy lại:** Theo ngoại lệ chặng 0, chỉ chạy ba lệnh Nghiệm thu. Cả ba đều đạt. (1) `scripts/lint-core.sh` trên worktree in `LINT OK`, mã 0. Chạy từ `crates/emberkv-core/src` và từ `/` bằng đường dẫn tuyệt đối cũng in `LINT OK`. (2) `scripts/lint-core.sh --self-test` in `LINT SELF-TEST OK`, mã 0, chạy khoảng 2,2 giây. (3) Trên bản chép trong `/tmp/r9`, thêm `use std::collections::HashMap;` vào cuối `crates/emberkv-core/src/lib.rs` thì lint báo `lib.rs:8: forbidden string HashMap`, in `LINT FAILED`, mã 1. Bỏ dòng đó thì lint in `LINT OK`, mã 0. Sau khi kiểm, `git status --porcelain=v1` của worktree rỗng.
- **Kết luận:** **CHẶN**. Phát hiện duy nhất của lần 8 đã được sửa, kể cả các biến thể. Mọi phát hiện CHẶN và NÊN SỬA của lần 1–8 vẫn đúng như đã sửa. Lint không báo nhầm trên code lõi thật của các nhánh sau. Lý do CHẶN là một lỗ còn lại: các macro in ra màn hình của prelude std (`println!`, `eprintln!`, `print!`, `eprint!`, `dbg!`) làm I/O mà không viết ra đường dẫn std nào. Cả Cargo, clippy lẫn lint đều cho qua. Theo tiêu chí lần 9, lỗ này không thuộc nhóm (a) hay (b) của D-21 (xem phát hiện 1). Nếu người điều phối xếp các macro này vào phần "kể cả qua macro" mà D-21 giao cho review bằng mắt, thì phát hiện 1 hạ xuống GHI CHÚ và lần này đạt.

### Phát hiện

| # | Mức | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | CHẶN | `scripts/lint-core.sh:298-340` (`scan_tokens`), `:29-31` | Lint bỏ lọt I/O ra stdout/stderr qua các macro của prelude std: `println!`, `print!`, `eprintln!`, `eprint!`, `dbg!`. Đây là cách viết Rust bình thường nhất, và người viết lõi dễ vô tình dùng nhất (in gỡ lỗi). Không có đường dẫn `std::` nào được viết ra, nên danh sách cho phép không có gì để kiểm. Lỗ này không thuộc nhóm (a) của D-21: không có suy luận kiểu trên giá trị của một kiểu std. Nó cũng không thuộc nhóm (b): tác giả không tự ghép token, macro std tự mở ra thành `$crate::io::_print`. Theo quyết định (3) của người điều phối, đường dẫn trong macro chỉ được lọt khi tên thuộc danh sách cho phép hoặc ghép từ các đối số tách rời. `io` không thuộc trường hợp nào. Lint đã chặn `std::println!` (`std::println is not in the allowlist`) và `std::io::stdin()`, chỉ dạng trần là lọt. clippy cũng không bắt, vì `print_stdout` và `dbg_macro` thuộc nhóm restriction, không nằm trong `clippy::all`. Lần 1 đã nêu `println!`/`eprintln!` ở mức GHI CHÚ #8, như một khoảng trống của spec trước D-21. Hướng sửa rẻ, giống cách đang làm với `include`: trong lượt token, trượt khi gặp định danh `print`, `println`, `eprint`, `eprintln`, `dbg` đứng ngay trước `!`. Thêm các ca này vào `--self-test`. | Thêm vào cuối `lib.rs` của bản chép (vẫn giữ `#![forbid(unsafe_code)]`): `pub fn step(x: u32) -> u32 { println!("step {x}"); eprintln!("debug {x}"); dbg!(x) + 1 }`. `cargo check --offline -p emberkv-core` qua, `cargo build` qua, `cargo clippy --offline -p emberkv-core -- -D warnings` qua (mã 0), lint in `LINT OK`, mã 0. Đặt `eprintln!` hay `dbg!` trong `src/sub/mod.rs` cũng cho cùng kết quả. Viết `std::println!(..)` thì lint trượt. |
| 2 | GHI CHÚ | `scripts/lint-core.sh:52-62`, `:391-392`, `:298-340` | `HashMap`, `HashSet` và `RandomState` chỉ được lượt chuỗi kiểm. Lượt token cho qua `std::collections::…` vì `collections` nằm trong danh sách cho phép. Lượt chuỗi bỏ mọi dòng bắt đầu bằng `//`, kể cả khi dòng đó thật ra nằm giữa một chuỗi nhiều dòng hay một chú thích khối, rồi code thật đứng ngay sau dấu đóng. Cần cố tình mới viết như vậy, và `cargo fmt` sẽ đẩy item sang dòng mới nên lint bắt lại được (đã thử với `rustfmt`). Vì thế chỉ ghi GHI CHÚ. Hướng sửa một dòng: lượt token cũng trượt khi gặp định danh `HashMap`, `HashSet`, `RandomState`. | `lib.rs`: dòng 1 `pub const S: &str = "`, dòng 2 `//"; pub type M = std::collections::HashSet<u8>;`. Cargo qua, lint in `LINT OK`. Tương tự: dòng 1 `/* multi-line note`, dòng 2 `// */ pub type R = std::collections::hash_map::RandomState;`. Cargo qua, lint in `LINT OK`. |
| 3 | GHI CHÚ | `scripts/lint-core.sh:413-457`, `:717` | Lint chỉ quét `src` (đúng chữ Hợp đồng), nhưng manifest có thể dời gốc thư viện ra ngoài `src`. Phép kiểm manifest chỉ xét dependency. Script đã chặn `#[path]` với lý do "kéo vào code mà phép quét không thấy"; `[lib] path` và `build.rs` cùng loại, nhưng ở mức manifest. Cần cố tình mới gặp, giống nhóm build script mà prompt xếp vào GHI CHÚ. Có thể bịt rẻ: `cargo metadata` đã trả `targets[].src_path`, chỉ cần đòi mọi target trừ `custom-build` nằm dưới `src`. | Trong bản chép: tạo `crates/emberkv-core/lib/core.rs` chứa `#![forbid(unsafe_code)]` và `pub fn p() -> bool { std::fs::metadata(".").is_ok() }`, rồi thêm `[lib]` + `path = "lib/core.rs"` vào `crates/emberkv-core/Cargo.toml`. Cargo qua, lint in `LINT OK`. Một `build.rs` cạnh `Cargo.toml` gọi `std::fs::read_dir` cũng qua cả hai. |
| 4 | GHI CHÚ | `scripts/lint-core.sh:19` | Chú thích đầu file nói `core::` không bị giới hạn vì "they hold no I/O". Điều đó đúng với I/O, nhưng `core::arch` có lệnh đọc bộ đếm thời gian và lệnh sinh số ngẫu nhiên phần cứng. Trên toolchain 1.101, `_rdtsc` vẫn là `unsafe`. Riêng `_rdrand64_step` gọi được không cần `unsafe` bên trong một hàm `#[target_feature(enable = "rdrand")]`. Gọi hàm đó từ code thường lại cần `unsafe`, trừ khi build cả crate với cờ target-feature, tức là cố tình. Gợi ý: chặn thêm `core::arch` cho chắc. | `#[target_feature(enable = "rdrand")] fn r() -> u64 { let mut x = 0; core::arch::x86_64::_rdrand64_step(&mut x); x }`: Cargo qua, lint qua. Thêm `pub fn call() -> u64 { r() }` thì Cargo báo E0133. `core::arch::global_asm!` bị `#![forbid(unsafe_code)]` chặn. |
| 5 | GHI CHÚ | `scripts/lint-core.sh:29-31` | Vài cách viết khác chạm gần R4 mà lint không bắt. Chúng không nằm trong danh sách của INV-14 và do review bằng mắt gánh: `thread_local!` (trạng thái ẩn theo từng luồng), `env!`/`option_env!` (đọc biến môi trường lúc biên dịch), `&x as *const u8 as usize` (giá trị phụ thuộc ASLR; dùng làm khóa sắp xếp thì mất tính tất định). Các giới hạn D-21 vẫn tái hiện được: ví dụ macro `macro_rules! call { ($m:ident) => { std::$m::read(".").is_ok() }; }` gọi bằng `call!(fs)`. | Mỗi dòng sau, thêm riêng vào `lib.rs`, đều qua Cargo và lint: `thread_local! { static C: std::cell::Cell<u64> = const { std::cell::Cell::new(0) }; }` · `pub const H: &str = env!("HOME");` · `pub fn seed() -> usize { let x = 0u8; &x as *const u8 as usize }` · macro `call!(fs)` ở trên. |
| 6 | GHI CHÚ | `scripts/lint-core.sh:61`, `:79-85`, `:306` | Các dương tính giả còn lại đều thuộc loại đã được chấp nhận. (a) `rand::` khớp chuỗi con theo đúng chữ Hợp đồng, nên một module lõi tên `operand`, `brand`… bị từ chối. (b) `std::hash::Hash`, `std::ptr::NonNull`, `std::sync::Arc`, `std::alloc::Layout` bị từ chối theo quyết định (1); `core::hash::Hash` qua, nên `impl Hash` vẫn viết được. (c) Trường `include` và chuỗi `"unsafe"` bị từ chối theo quyết định (2) và theo Hợp đồng. Không cần sửa. Ghi lại để người viết lõi biết trước. | `pub mod operand { pub struct Kind; } pub fn p() -> operand::Kind { operand::Kind }`: Cargo qua, lint báo `forbidden string rand::`. `use std::hash::{Hash, Hasher};`: lint báo `std::hash is not in the allowlist`. |

### Đã kiểm những gì

- Đọc `AGENTS.md`, spec T-0.3 và mục "Ngoại lệ của chặng 0" trong `docs/stages/stage-0.md`, INV-14, D-21 (bản đã cập nhật sang danh sách cho phép), `process/TEMPLATES.md` và các báo cáo lần 1–8.
- **Phát hiện lần 8 đã được sửa.** `#! /* crate config */ [forbid(unsafe_code)] use std::{fs};` bị chặn. Các biến thể cũng bị chặn: chú thích dòng `#! // …` rồi `[` ở dòng sau, chú thích lồng `/* a /* b */ c */`, nhiều chú thích nối nhau, BOM đứng trước, U+200E giữa `#!` và `[`. Shebang thật (`#!/usr/bin/env rust-script`) vẫn được bỏ đúng một dòng, và `use` ở dòng 2 bị bắt. Hướng lệch duy nhất so với rustc đều là hướng an toàn: rustc coi chú thích tài liệu hay NBSP sau `#!` là token, nên bỏ dòng như shebang, còn lint vẫn quét dòng đó.
- **Chạy lại các ca CHẶN và NÊN SỬA của lần 1–7 trên bố cục thật** (bản chép `/tmp/r9`), mỗi ca đối chiếu bằng `cargo check --offline -p emberkv-core`. Các ca sau đều trượt đúng như mong đợi:
  - import gộp, nhiều dòng, lồng, glob; `std::{self as s}`; `r#fs`; chú thích xen giữa token;
  - `include` và `#[path]` tách dòng; `cfg_attr(.., path = ..)`; `return ::std::…`; `pub use std` cùng `crate::std::…`;
  - `Path::read_dir`; `'\x1b','"'`; U+200E; bí danh `include` (qua `std::`, tên trần, `r#include`, `std::prelude::v1`); `use<>`; `'r#use`; `#! [`.
  - Các ca từng báo nhầm đều qua: `Duration` (trực tiếp, trong nhóm, có bí danh), `unsafé` với U+0301, `unsafeि`, `#[cfg(path)]`, `struct r#use`, BOM trước `//`.
  - Phần manifest và đầu vào đều trượt: `[dependencies] # …`, `[target.'cfg(unix)'.dev-dependencies]`, `[build-dependencies]`, `package =` đổi tên, gói `emberkv-buf` giả ngoài workspace, thiếu `Cargo.toml`, thiếu `src`, file quyền `000`, symlink hỏng, file có NUL, file `.inc`, symlink file và thư mục. Hai file `.cargo/config` rỗng không còn làm hỏng JSON: lint in `LINT OK`. Tham số lạ cho mã 2.
- **Thử phá bản mới** (khoảng 60 ca Rust):
  - Các dạng `use` sau đều bị bắt: `use {std::fs}`, `use {std::{fs}}`, `use std::{{fs}}`, `use ::{std::{fs}}`, `use std::time::{{Instant}}`, `std::time::{self as t}`, `std::{fs::{self}}`, `std::{collections::BTreeMap, *}`, `use std::{fs}` sinh từ `macro_rules!`.
  - Các vị trí đường dẫn khác cũng bị bắt: `<std::time::Instant>::now()`, `Vec<std::time::Instant>`, `where T: Into<std::time::SystemTime>`.
  - Bộ tách token không bị lừa bởi literal `c"…"`, `br##"…"##`, `'\u{1F600}'`, `b'\''`, `'\\'`, chuỗi ngắt dòng bằng `\`, nhãn `'outer`, lifetime đứng trước char, số `1.max(2)`.
  - Các ca lọt được ghi ở phát hiện 1–5.
- **Dương tính giả:** một file lõi 124 dòng qua cả Cargo và lint. File dùng hầu hết module trong danh sách: `any`, `borrow`, `cell`, `cmp`, `collections` (kể cả `btree_map::{self, Entry}` và `self as coll`), `convert`, `error`, `fmt` (cả `Write as _`), `hint`, `iter`, `marker`, `mem`, `num`, `ops`, `rc`, `str`, `string`, `vec`, `boxed`/`option`/`result` trong một nhóm, `time::Duration as Dur`, `f64::consts`, `ascii`, `array`, `slice`, `char`, `core::hash`, `core::sync::atomic`. Nó còn có module tự đặt tên `fs` và `time`, biến `fs`, `fsync_count`, `operand`, chuỗi chứa `include!` và `use std::{fs}`, `include_str!`/`include_bytes!`, enum variant `Instant`, `#[cfg(test)]`. `use std::{fmt, cmp};` cũng qua.
- **Code lõi thật của các nhánh sau:** chép lint hiện tại vào bản `git archive` của `task/T-1.9`, `T-2.4` (7.988 dòng lõi), `T-2.5`, `T-2.7`, `T-2.8`, `T-2.9`. Cả sáu bản đều in `LINT OK`. Lõi T-2.4 chỉ dùng `std::collections::BTreeMap`, `std::fmt`, `std::rc::Rc`, `core::mem`, `core::array`. `emberkv-buf` và `emberkv-hash` của T-2.4 không làm I/O và không tái xuất `HashMap`.
- **Hợp đồng:**
  - `set -euo pipefail` ở dòng 35, là lệnh đầu tiên sau chú thích. Script chạy được từ mọi thư mục.
  - Dòng bắt đầu bằng `//` được bỏ qua. `unsafe` đứng riêng bị bắt, `unsafe_code` qua.
  - Manifest được kiểm cả dependency thường, dev, build và theo target.
  - `--self-test` tạo thư mục bằng `mktemp -d` theo `TMPDIR` (đã thử với `TMPDIR=/tmp/r9tmpdir`), mỗi chuỗi cấm một file riêng, dọn sạch sau khi chạy (còn lại 0 mục).
  - Dòng cuối là `LINT OK` / `LINT SELF-TEST OK`.
- Mọi thử nghiệm đặt trong `/tmp`. Không sửa gì trong worktree.

### Chưa kiểm được

- Chưa thử proc-macro: dependency ngoài `emberkv-buf`/`emberkv-hash` đều bị phép kiểm manifest chặn, nên không dựng được ca trong lõi. Chưa thử macro `#[macro_export]` của `emberkv-buf`/`emberkv-hash` làm I/O hộ lõi; đó là việc của review các crate đó.
- Chỉ chạy trên WSL Ubuntu 24.04 với GNU coreutils (`timeout`, `mktemp`) và Python 3 của máy. Chưa thử trên macOS/BSD.
- Self-test bị ngắt giữa chừng (SIGINT/SIGPIPE) thì để lại thư mục tạm, vì trap `RETURN` không chạy. Hợp đồng không đòi điều này, nên chỉ ghi lại.

_Review lần 9 do agent con Claude ngữ cảnh mới thực hiện (bộ lọc an ninh của Codex chặn các review về lint)._

## Review lại lần 10

- **Commit:** `2dcb8b9` (`T-0.3: fix review: print macros, hashed identifiers, core::arch, lib root and build script`). Phạm vi `98ae308..HEAD` chỉ có commit này, đã xem bằng `git show`. Commit chạm hai file: `scripts/lint-core.sh` (+37/−2) và dòng T-0.3 trong `docs/STATE.md` (chuyển sang REVIEW). Cả hai đều trong phạm vi. Tiền tố commit đúng R7.
- **Cổng chạy lại:** Theo ngoại lệ chặng 0, chỉ chạy ba lệnh Nghiệm thu. Cả ba đều đạt.
  1. `scripts/lint-core.sh` trên worktree in `LINT OK`, mã 0. Chạy từ `/`, từ `crates/emberkv-core/src` và qua một đường dẫn symlink tới repo cũng in `LINT OK`.
  2. `scripts/lint-core.sh --self-test` in `LINT SELF-TEST OK`, mã 0, chạy khoảng 5,3 giây.
  3. Trên bản chép `/tmp/r10`: thêm `use std::collections::HashMap;` vào `crates/emberkv-core/src/lib.rs` thì lint báo `lib.rs:8: forbidden string HashMap` và `lib.rs:8: identifier HashMap`, in `LINT FAILED`, mã 1. Bỏ dòng đó thì lint in `LINT OK`, mã 0.

  Sau khi kiểm, `git status --porcelain=v1` của worktree rỗng.
- **Kết luận:** **ĐẠT**. Phát hiện CHẶN duy nhất của lần 9 (macro in của prelude) đã được sửa, kể cả các biến thể. GHI CHÚ 2–4 của lần 9 đã được xử lý. Không thấy hồi quy nào trên các ca CHẶN và NÊN SỬA cũ. Lint in `LINT OK` trên code lõi thật của sáu nhánh. Không có cách viết Rust bình thường nào ngoài nhóm (a) và (b) của D-21 lọt được lint. Phát hiện mới mạnh nhất chỉ ở mức NÊN SỬA: dương tính giả khi một biến hay trường tên `print` hoặc `dbg` đứng trước `!=` (phát hiện 1).

### Phát hiện

| # | Mức | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | NÊN SỬA | `scripts/lint-core.sh:315-316`, `:196-199` (bộ tách token) | Phép kiểm macro in mới có dương tính giả trên code lõi hợp lệ. Nguyên nhân: bộ tách token cắt `!=` thành hai punct `!` và `=`. Vì thế một định danh `print`, `println`, `eprint`, `eprintln` hay `dbg` đứng ngay trước `!=` bị báo là `print! writes to stdout/stderr`. Một trường hay biến bool tên `print` hoặc `dbg` là cách viết Rust bình thường, dù không phổ biến. Thông báo lỗi lại chỉ sai chỗ, nên người viết lõi khó hiểu vì sao bị chặn. Cách sửa rẻ: chỉ báo khi token sau `!` là `(`, `[` hoặc `{`, tức là thêm `vals[idx+2]` nằm trong ba dấu đó. Hoặc bộ tách token giữ `!=` làm một punct. Nên thêm một ca `pass` vào `--self-test`. | Thêm vào `lib.rs` của bản chép: `pub struct Cfg { pub print: bool, pub dbg: u8 }` và `pub fn diff(a: &Cfg, b: &Cfg) -> bool { a.print != b.print \|\| a.dbg != b.dbg }`. `cargo check` qua. Lint báo `lib.rs:9: print! writes to stdout/stderr` và `lib.rs:9: dbg! writes to stdout/stderr`, in `LINT FAILED`. Hai cách viết sau cũng trượt như vậy: `pub fn f(print: u32) -> bool { print != 0 }` và `let println = x; println!=0`. Các dạng `!dbg`, `print == 1` thì qua. |
| 2 | GHI CHÚ | `scripts/lint-core.sh:319-321` | Phép kiểm `core::arch` chỉ bắt khi `core`, `::` và `arch` đứng liền nhau. Dạng nhóm trong `use` lọt: `use core::{arch::x86_64::_rdtsc};`, `use ::core::{arch};`, `use core::{arch::x86_64 as a};`. Dạng bí danh `use core::arch as a;` thì bị bắt. Hậu quả vẫn bị chặn ở chỗ khác. Gọi `_rdtsc()` từ hàm thường báo E0133 (cần `unsafe`, mà `#![forbid(unsafe_code)]` và lint cấm `unsafe`). `_rdrand64_step` chỉ gọi được bên trong hàm `#[target_feature(enable = "rdrand")]`, và gọi hàm đó từ code thường lại cần `unsafe`. Vì vậy, như lần 9 #4, đây chỉ là GHI CHÚ. Nếu muốn kín, cách sửa là cho `core` đi qua cùng bộ phân tích cây `use` mà `std` đang dùng (cấm nhánh `arch`). | `use core::{arch::x86_64::_rdtsc}; pub fn r() -> bool { _rdtsc as usize != 0 }`: Cargo qua, lint `LINT OK`. `#[target_feature(enable = "rdrand")] fn r() -> u64 { use core::{arch::x86_64 as a}; let mut x = 0; a::_rdrand64_step(&mut x); x }`: Cargo qua, lint `LINT OK`. Thêm `pub fn r2() -> u64 { _rdtsc() }` thì Cargo báo E0133. |
| 3 | GHI CHÚ | `scripts/lint-core.sh:474`, `:451-457` | Lỗi gốc thư viện ngoài `src/` và lỗi có build script được in dưới tiêu đề `forbidden dependency of emberkv-core (…)`, dù đây không phải dependency. Chỉ là chữ, không ảnh hưởng kết quả. Có thể đổi tiêu đề thành `forbidden manifest setting`. | Thêm `build.rs` cạnh `Cargo.toml` của lõi. Lint in `forbidden dependency of emberkv-core (crates/emberkv-core/Cargo.toml):`, tiếp theo là `build script crates/emberkv-core/build.rs is not allowed`. |

GHI CHÚ 5–6 của lần 9 (`thread_local!`, `env!`, con trỏ thành số, macro ghép đường dẫn; dương tính giả `rand::`/`std::hash`) giữ nguyên theo D-21. Không ghi lại thành phát hiện mới.

### Đã kiểm những gì

- Đọc spec trong prompt lần 10, phần D-21 và quyết định của người điều phối được nhắc lại trong đó, INV-14, `process/TEMPLATES.md`, và báo cáo lần 9 (phát hiện 1–6).
- **Phát hiện 1 của lần 9 đã được sửa.** Lint bắt các trường hợp sau:
  - `println!`, `eprintln!` và `dbg!` trong cùng một hàm;
  - `println /* c */ ! (..)`, có chú thích chen giữa;
  - `r#println!`;
  - `::std::println!`;
  - bí danh `use std::prelude::v1::println as say;` và `use std::eprintln as e;` (đều trượt vì `std::prelude`/`std::eprintln` không có trong danh sách cho phép);
  - `use std::prelude::rust_2021::*;`;
  - macro `macro_rules! log` bọc `eprintln!`.
- **GHI CHÚ 2 của lần 9:** hai ca tái hiện (chuỗi nhiều dòng `"\n//"; …HashSet` và chú thích khối `/* …\n// */ …RandomState`) giờ trượt nhờ lượt token (`identifier HashSet`, `identifier RandomState`).
- **GHI CHÚ 3 của lần 9:** lint trượt ở các ca `[lib] path = "lib/core.rs"`, `path = "src/../lib/core.rs"` (đã qua realpath), `build.rs` tự dò và `build = "tools/b.rs"`. Lint qua ở các ca `build = false` có `build.rs`, gốc thư viện `src/core.rs`, và test tích hợp trong `tests/` dùng `std::panic`.
- **GHI CHÚ 4 của lần 9:** `core::arch::…` và `use core::arch as a` bị bắt. Dạng nhóm lọt, xem phát hiện 2. `std::arch::is_x86_feature_detected!` trượt vì `std::arch` không có trong danh sách cho phép.
- **Self-test bắt được đột biến:** tắt lần lượt từng phép kiểm mới (macro in, `HASHED`, `core::arch`, `custom-build`, gốc thư viện ngoài `src`). Lần nào `--self-test` cũng in `LINT SELF-TEST FAILED`, kèm đúng ca bị lọt.
- **Hồi quy các ca CHẶN và NÊN SỬA cũ** (mỗi ca đối chiếu bằng `cargo check --offline -p emberkv-core`):
  - Các ca sau vẫn trượt: `use std::{fs}`, `std::{collections::BTreeMap, fs::{self as f}}`, `std::r#fs`, `::std::fs::…`, `std::time::{Duration, Instant}`, `SystemTime`/`UNIX_EPOCH`, `std::thread`, `std::net`, `std::env`, `std::io::stdin`, `use std;`, `use std::*;`, `extern crate std as s;`, `use std::include as load;`, `#[path = …]`, `unsafe {}`.
- **Dương tính giả:** các ca sau đều qua cả Cargo lẫn lint:
  - `use std::{fmt, cmp};`;
  - nhóm `std::{collections::{BTreeMap, VecDeque}, rc::Rc, cell::RefCell, fmt::{self, Write as _}, time::Duration as D}`;
  - `std::time::Duration` và `core::time::Duration`;
  - `use std::collections::*;`, `hash_map::DefaultHasher`, `hash_map::Entry as E`;
  - chú thích tài liệu `/// Unlike HashMap …`;
  - chuỗi `"call include!(x) or println!(y)"`;
  - biến `fs`, `fsync`;
  - module `archive` và biến tên `core`;
  - `!dbg`, `print == 1` trong `#[cfg(test)]`.

  Riêng ca `print != …` bị báo nhầm, xem phát hiện 1.
- **Code lõi thật của các nhánh:** chép lint hiện tại vào bản `git archive` của từng nhánh. Cả sáu nhánh đều in `LINT OK`:
  - `task/T-1.9` (`fabdace`), `T-2.8` (`0b68d64`), `T-2.9` (`95978c7`): mỗi nhánh khoảng 1.668 dòng lõi;
  - `T-2.4` (`4125707`): 7.988 dòng;
  - `T-2.5` (`9598e73`): 7.900 dòng;
  - `T-2.2` (`e830833`): 3.801 dòng. Nhánh này **đã dời** test dùng `std::panic` ra `crates/emberkv-core/tests/index_panic.rs`.
- **Hợp đồng:**
  - `set -euo pipefail` ở dòng 38. Script chạy được từ mọi thư mục.
  - `--self-test` dùng `mktemp -d` theo `TMPDIR` (đã thử với `TMPDIR=/tmp/r10tmp`) và dọn sạch sau khi chạy (còn 0 mục).
  - Dòng cuối là `LINT OK` / `LINT SELF-TEST OK`.
- Mọi thử nghiệm đặt trong `/tmp` (đã xóa sau khi xong). Không sửa gì trong worktree.

### Chưa kiểm được

- Lần này làm ngắn gọn theo yêu cầu. Chưa chạy lại toàn bộ khoảng 60 ca phá bộ tách token của lần 9, cũng như các ca manifest cũ (quyền `000`, symlink hỏng, NUL, `.cargo/config`). Lý do: commit này không chạm bộ tách token hay phần đọc đầu vào. Phép kiểm manifest chỉ được thêm vòng lặp `targets`.
- Chưa thử proc-macro và macro `#[macro_export]` của `emberkv-buf`/`emberkv-hash` (giống lần 9).
- Chỉ chạy trên WSL Ubuntu 24.04 với Python 3 và GNU coreutils của máy.

_Review lần 10 do agent con Claude ngữ cảnh mới thực hiện._
