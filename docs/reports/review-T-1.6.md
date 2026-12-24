# Review T-1.6

- **Commit:** `8fb7178d0e40449fdb6941efcc8ce85fa5a0a646`
- **Cổng chạy lại:** `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` và `scripts/lint-core.sh` đều đạt. Workspace qua 100 test, trong đó có 38 test `SimDisk`.
- **Kết luận:** CHẶN

## Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | CHẶN | [disk.rs:345](crates/emberkv-sim/src/disk.rs:345) | Khi `Sync` làm bền lần ghi nộp sau, `make_durable` xoá byte của lần ghi nộp trước còn chưa bền. Hợp đồng yêu cầu lần ghi trước vẫn phủ lên `stable` khi đã hoàn tất, và vẫn có thể được áp khi crash. Test `durable_later_write_shadows_earlier_pending_write` đang khẳng định hành vi ngược với hợp đồng. | Nộp A (`0x11`) rồi B (`0x22`) vào cùng khối ở offset 0. Hoàn tất B, nộp `Sync`, hoàn tất A, rồi hoàn tất `Sync`. Chỉ B được sync, nên `read` và `read_at` phải thấy `0x11` từ A. Crash với cả ba tỉ lệ bằng 0 cũng phải áp A. Cả trước lẫn sau crash thực tế đều thấy `0x22`. A vẫn bị bỏ khi crash áp trọn nếu nó chưa hoàn tất. |
| 2 | CHẶN | [disk.rs:275](crates/emberkv-sim/src/disk.rs:275), [disk.rs:308](crates/emberkv-sim/src/disk.rs:308) | `WriteToken` và `SyncToken` từ đĩa khác được chấp nhận nếu trùng số thứ tự với token đang chờ. Hợp đồng yêu cầu panic khi gặp token lạ. Các test hiện có chỉ thử token ngoại lai có số thứ tự ngoài khoảng đã cấp. | Tạo hai đĩa và nộp một ghi trên mỗi đĩa. Truyền token ghi đầu tiên của đĩa A vào `complete_write` của đĩa B. Ghi trên B hoàn tất. Lặp lại với hai token sync đầu tiên thì token của A làm bền ghi đang chờ sync trên B. Cả hai lời gọi đều trả về bình thường. |
| 3 | NÊN SỬA | [disk.rs:768](crates/emberkv-sim/src/disk.rs:768) | Kiểm tra xác suất rách lỗ chỗ còn rộng. Đổi xác suất áp mỗi khúc từ `1/2` sang `4/9` vẫn qua cả 38 test `SimDisk`. Nghiệm thu 5 về tính nguyên vẹn của từng khúc 512 byte và sự xuất hiện của kết quả ngoài dạng tiền tố vẫn được kiểm. | Trên bản sao, đặt `HOLE_APPLY_NUM = 4` và `HOLE_APPLY_DEN = 9`, rồi chạy `cargo test -p emberkv-sim --lib disk::tests`. |
| 4 | NÊN SỬA | [disk.rs:431](crates/emberkv-sim/src/disk.rs:431) | `trim` bỏ dữ liệu nhưng giữ mục theo dõi của các lần ghi đã hoàn tất và bị trim toàn bộ. Trong một lần chạy không có sync hay crash, số mục giữ lại tăng theo số lần ghi vào cùng một khối. | Lặp 10.000 lần `submit_write`, `complete_write`, `trim` trên một khối tại `SEG_BASE`. Khối đọc ra 0 và `is_stable` trả `true`, còn `Debug` báo `stable_blocks: 0` và `pending_writes: 10000`. |

## Đã kiểm những gì

- Đọc `git log --oneline -5`, `git show` và đối chiếu từng mục Hợp đồng cùng 12 tiêu chí Nghiệm thu. Các test `ac1`–`ac12` qua trên commit gốc. Ca bổ sung kiểm cả `Sync` hoàn tất ngược thứ tự, đọc không căn lề, đĩa thưa sát giới hạn `u64` và token cũ sau khi đã cấp token mới.
- Kiểm INV-10 tại `SEG_BASE`, dưới `SEG_BASE` và với lần ghi cắt qua ranh giới. Dấu có hiệu lực ngay lúc nộp, tồn tại qua sync và được gỡ đúng phạm vi khi trim hoặc crash.
- Kiểm bốn số phận khi crash với các profile cực trị và profile hỗn hợp `10/20/30/40`. Hai tiến trình độc lập cho ảnh đĩa giống từng byte ở mỗi seed `0`, `1`, `42` và `u64::MAX`. Ảnh của seed `0` và `1` khác nhau.
- Bảy biến thể làm test trượt, gồm làm bền khi hoàn tất ghi, lấy mốc sync lúc hoàn tất sync, đổi đơn vị rách thành 1024 byte, đổi xác suất lỗ chỗ thành `1/3`, làm lệch tỉ lệ profile, bỏ dấu INV-10, và hai kiểm tra về token qua crash và tính tất định. Tổng cộng tám biến thể làm test trượt nếu tính riêng hai kiểm tra cuối. Biến thể `4/9` ở phát hiện 3 qua cả bộ test.
- Soát R4 bằng mắt theo D-21 ở commit `97fa663`, gồm lời gọi qua kiểu suy luận, macro và phụ thuộc của `emberkv-core`. Không thấy I/O lúc chạy, đọc đồng hồ, sinh số ngẫu nhiên, tạo luồng, `HashMap`/`HashSet` chuẩn hay `unsafe` trong lõi. `include_str!` chỉ nạp mã nguồn khi biên dịch một unit test có sẵn. Mọi thử nghiệm chạy trong `/tmp`, và worktree sạch sau review.

## Chưa kiểm được

- `scripts/check.sh` và `scripts/sim.sh quick` vì nhánh chưa có hai script.
- INV-13 ở cấp `Runner`. Phép so thực nghiệm trong lượt này bao phủ ảnh đĩa của `SimDisk` sau crash.
## Review lại lần 2

- **Commit:** `acbb96fb1cafdb02441d8089d59eb5a7e6efe1aa` (`T-1.6: fix review keep earlier pending writes over a later synced write, tag tokens with their disk, tighten holes test, forget fully trimmed writes`)
- **Cổng chạy lại:** `cargo fmt --all -- --check` đạt, `cargo clippy --workspace --all-targets -- -D warnings` đạt, `cargo test --workspace` đạt 107 test, trong đó có 45 test `SimDisk`, và `scripts/lint-core.sh` trả `LINT OK`.
- **Kết luận:** CHẶN

### Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | CHẶN | [disk.rs:358](crates/emberkv-sim/src/disk.rs:358) | Khi cùng một `Sync` phủ hai lần ghi chồng nhau, `complete_sync` áp chúng theo thứ tự hoàn tất. Lần ghi nộp trước có thể ghi đè lần nộp sau, làm đổi dữ liệu đang đọc được ngay khi `Sync` hoàn tất. Ca này qua trên `a4ada8f` và trượt trên `acbb96f`. | Nộp A (`0x11`) rồi B (`0x22`) vào cùng khối tại offset 0. Hoàn tất B rồi A, sau đó nộp và hoàn tất một `Sync` phủ cả hai. Trước `Sync`, `read` thấy `0x22`. Ngay sau `Sync` và sau crash với `lose_pct = 100`, mã hiện tại trả `0x11`. Kết quả cần giữ là `0x22`. |
| 2 | NÊN SỬA | [disk.rs:468](crates/emberkv-sim/src/disk.rs:468) | `trim` quét lại danh sách khối của cùng một lần ghi sau mỗi khối bị bỏ. Chi phí quét tăng theo bình phương số khối khi trim toàn bộ một lần ghi lớn. | Nộp và hoàn tất một lần ghi 32.768 khối từ `SEG_BASE`, rồi đo riêng `trim` toàn vùng ở chế độ `--release`. Lượt đo mất khoảng 136 ms trên `acbb96f` và 5,4 ms trên `a4ada8f`. |
| 3 | NÊN SỬA | [disk.rs:804](crates/emberkv-sim/src/disk.rs:804) | `ac5_holes` kiểm tỷ lệ áp gộp nên có thể bỏ lọt sai lệch theo vị trí, dù hợp đồng quy định xác suất `1/2` cho từng khúc 512 byte. | Trên bản sao, vẫn rút RNG cho mỗi khúc nhưng luôn áp khúc đầu và luôn bỏ khúc thứ hai của mỗi khối, giữ nguyên quyết định RNG ở các khúc còn lại. `cargo test -p emberkv-sim --lib disk::tests` vẫn qua cả 45 test. |
| 4 | GHI CHÚ | [disk.rs:477](crates/emberkv-sim/src/disk.rs:477), [disk.rs:508](crates/emberkv-sim/src/disk.rs:508) | Sau khi A bị trim hết, crash vẫn rút RNG cho A nếu A chỉ mới nộp. Nếu A đã hoàn tất trước `trim`, mục theo dõi bị xoá và crash bỏ qua lượt rút đó. Chi tiết này đổi mẫu rách của B. Hợp đồng chưa nói rõ lần ghi đã bị trim hết có còn nhận số phận khi crash hay không. | Nộp A tại `SEG_BASE`, trim hết A, rồi nộp và hoàn tất B ở khối kế tiếp. Crash với seed `7` và `holes_pct = 100`. Nếu hoàn tất A trước `trim`, B áp các khúc theo mẫu `11110111`. Nếu A chỉ mới nộp, mẫu là `01001001`. |

### Đã kiểm những gì

- Đọc `git log --oneline a4ada8f..HEAD` và `git show` của commit trong khoảng này. Đối chiếu toàn bộ T-1.6 với Hợp đồng, 12 tiêu chí Nghiệm thu và mục 3–4 của `docs/sim.md`.
- Chạy lại cả bốn phát hiện cũ. Khi `Sync` chỉ phủ B, A vẫn phủ `stable` nếu đã hoàn tất và vẫn nhận số phận khi crash nếu chưa hoàn tất. Hai loại token ngoại lai trùng số thứ tự đều gây panic trước khi đổi trạng thái, và token thật vẫn dùng được. Biến thể `4/9` và `5/9` đều bị `ac5_holes` bắt. Sau 10.000 vòng ghi, hoàn tất và trim cùng một khối tại `SEG_BASE`, khối đọc ra 0, `is_stable` trả `true` và `pending_writes` bằng 0.
- Kiểm thêm `Sync` hoàn tất ngược thứ tự sau khi trim một phần rồi ghi lại, token cũ sau crash, đọc không căn lề, biên đĩa thưa sát giới hạn `u64` và dấu INV-10 tại ranh giới `SEG_BASE`.
- So ảnh đĩa sau crash từ hai tiến trình độc lập với các seed `0`, `1`, `42` và `u64::MAX`. Mỗi cặp cùng seed giống từng byte, kể cả khi một tiến trình tạo thêm 500 đĩa trước ca thử. Ảnh của seed `0` và `1` khác nhau.
- Soát R4 theo D-21 tại `97fa663`, gồm macro, lời gọi qua kiểu suy luận và phụ thuộc của `emberkv-core`. Mọi thử nghiệm chạy trên bản sao trong `/tmp`. Worktree sạch khi kết thúc.

### Chưa kiểm được

- `scripts/check.sh` và `scripts/sim.sh quick` vì hai script chưa có trên nhánh này.
- INV-13 ở cấp `Runner` vì nhánh chưa có `Runner`. Phép so tất định trong lượt này bao phủ ảnh đĩa của `SimDisk` sau crash.
## Review lại lần 3

- **Commit:** `b530af6af8af6d4ae0187d787ea38b0f850b035f` (`T-1.6: fix review sync applies covered writes in submission order, linear trim, per-position holes test, no crash draw for fully trimmed writes`)
- **Cổng chạy lại:** `cargo fmt --all -- --check` đạt. `cargo clippy --workspace --all-targets -- -D warnings` đạt. `cargo test --workspace` đạt 110 test, gồm 48 test `SimDisk`. `scripts/lint-core.sh` in `LINT OK`.
- **Kết luận:** ĐẠT

### Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | NÊN SỬA | [disk.rs:829](crates/emberkv-sim/src/disk.rs:829) | `ac5_holes` gộp các khúc cùng vị trí qua 16 khối, nên vẫn bỏ lọt sai lệch xác suất chỉ xảy ra ở khối đầu của một lần ghi. | Giữ lượt rút RNG cho mọi khúc, nhưng luôn áp khúc 0 và luôn bỏ khúc 1 của **khối đầu tiên**. Cả 48 test `SimDisk` vẫn qua, dù hai khúc này lần lượt được áp 100/100 và 0/100 lần. |
| 2 | NÊN SỬA | [disk.rs:1574](crates/emberkv-sim/src/disk.rs:1574) | Test về ghi bị trim hết chỉ so mẫu rách của lần ghi theo sau. Nó bỏ lọt lượt rút RNG cho một lần ghi bị trim hết ở cuối hàng, có thể làm đổi kết quả của lần crash kế tiếp khi dùng chung `Rng`. | Trên bản sao, thêm một lượt `profile.draw(rng)` cho mỗi lần ghi rỗng ở cuối hàng sau khi xử lý các lần ghi còn byte. Cả 48 test vẫn qua. Với seed `7`, nộp và hoàn tất B, rồi nộp A và trim hết A trước khi hoàn tất. Sau crash, mẫu của B vẫn là `11110111`, nhưng giá trị `rng.next_u64()` khác ca chỉ có B. |
| 3 | NÊN SỬA | [disk.rs:393](crates/emberkv-sim/src/disk.rs:393) | `complete_sync` có chi phí bậc hai khi cùng một sync phủ nhiều lần ghi chồng nhau. Với mỗi lần ghi được làm bền, `retain` quét lại danh sách ID còn lại của khối. | Nộp và hoàn tất lần lượt 8.192, 16.384 và 32.768 lần ghi một khối vào offset 0, rồi hoàn tất một sync phủ tất cả. Trung vị của 5 lượt đo riêng `complete_sync` ở chế độ `--release` lần lượt khoảng 9,1 ms, 34,0 ms và 173,3 ms. |
| 4 | NÊN SỬA | [disk.rs:488](crates/emberkv-sim/src/disk.rs:488) | Lần ghi bị trim hết trước khi hoàn tất vẫn giữ vùng cấp phát của `blocks` theo kích thước ban đầu. Phần cần giữ đến `complete_write` là thông tin để xác thực token. | Lặp 64 lần nộp ghi 4.096 khối tại `SEG_BASE` rồi trim hết ngay, giữ các token chưa hoàn tất. Đĩa đã bỏ toàn bộ dữ liệu và dấu INV-10, nhưng tổng vùng cấp phát của các `Vec` rỗng về dữ liệu vẫn là 4 MiB. |

### Đã kiểm những gì

- Đọc `git log --oneline 2f6b9cf..HEAD` và `git show` của commit sửa duy nhất. Đối chiếu toàn bộ Hợp đồng và 12 tiêu chí Nghiệm thu của T-1.6.
- Chạy lại hai ca sync chồng lấn. Khi cùng một sync phủ A và B, nộp A (`0x11`) trước B (`0x22`) rồi hoàn tất B trước A cho kết quả `0x22` cả trước sync, sau sync và sau crash với `lose_pct = 100`. Khi chỉ B thuộc mốc sync và A hoàn tất sau lúc nộp sync, `read` và `read_at` đổi từ `0x22` sang `0x11` lúc sync hoàn tất. B đã vào `stable`, còn A vẫn chưa bền và tiếp tục phủ lên B. Nếu A vẫn chỉ mới nộp, nó vẫn có thể được áp khi crash.
- Lập luận của agent về sync phù hợp với quy tắc lớp phủ trong spec. Một sync có thể đổi giá trị đọc khi lần ghi được chuyển vào `stable` đang che một lần ghi cũ hơn còn ở lớp phủ. Mô hình tham chiếu kiểm được cả hai trường hợp. Bỏ bước sắp theo thứ tự nộp làm trượt cả test ca cụ thể lẫn test mô hình. Biến thể chỉ làm bền khối đầu của mỗi lần ghi cũng bị test mô hình bắt. [Hợp đồng T-1.6](docs/stages/stage-1.md:304), [sim.md mục 3](docs/sim.md:48)
- Hai loại token ngoại lai trùng số thứ tự đều gây panic trước khi đổi trạng thái, và token thật vẫn dùng được. Sau 10.000 vòng ghi, hoàn tất và trim tại `SEG_BASE`, khối đọc ra 0, `is_stable` trả `true` và `pending_writes` bằng 0. Ca trim 32.768 khối có trung vị khoảng 5,0 ms trên commit hiện tại, so với 128,8 ms trên `acbb96f`.
- Các biến thể xác suất `4/9`, `5/9` và biến thể ép khúc đầu áp, khúc thứ hai bỏ ở **mọi** khối đều làm `ac5_holes` trượt. Với quyết định của người điều phối, seed `7` cho mẫu `11110111` và cùng trạng thái RNG sau crash dù lần ghi bị trim hết đã hoàn tất, chưa hoàn tất hay chưa từng tồn tại. Cũng đã kiểm ca lần ghi bị trim hết nằm cuối hàng và ca nó là lần ghi duy nhất.
- Kiểm thêm sync hoàn tất ngược thứ tự sau trim một phần và ghi lại, dấu INV-10 khi lần ghi cắt qua `SEG_BASE`, token cũ sau crash, đọc không căn lề và biên đĩa thưa sát `u64::MAX`. So từng byte và trạng thái RNG với mô hình crash độc lập qua 101 seed. Ảnh đĩa từ hai tiến trình độc lập khớp với các seed `0`, `1`, `42` và `u64::MAX`, kể cả khi một tiến trình tạo thêm 500 đĩa.
- Soát R4 bằng mắt theo D-21, gồm phụ thuộc, macro và lời gọi qua kiểu suy luận. Bản lint sau D-21 cũng trả `LINT OK` và `LINT SELF-TEST OK` trên bản sao. Mọi thử nghiệm chạy trong `/tmp`. Worktree sạch và `HEAD` giữ nguyên.

### Chưa kiểm được

- `scripts/check.sh`, `scripts/sim.sh quick` và INV-13 ở cấp `Runner`, vì nhánh này chưa có hai script và `Runner`. Phép so tính tất định ở lượt này bao phủ ảnh đĩa của `SimDisk` và trạng thái RNG sau crash.