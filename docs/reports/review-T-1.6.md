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