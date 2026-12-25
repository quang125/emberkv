# BUG-1: Byte trong value của client được nhận là bản ghi khi mở kho

- **Trạng thái:** ĐÃ SỬA
- **Mức:** CHẶN (agent đề xuất vì vi phạm INV-1, chờ người xác nhận)
- **Phát hiện bởi:** agent, khi soát lập luận của phép kiểm log hỏng (nay là D-25)
- **Hiện tượng:** Một client có quyền ghi gửi value chứa các byte của một bản ghi hợp lệ, đặt sao cho nó rơi đúng đầu một khối của segment D0.
  - (a) Bản ghi bên trong mang `epoch` bằng `u32::MAX`. Một PUT như vậy, đã trả `OK` và không cần vết rách nào, làm mọi lần mở kho sau đó dừng ở `Fatal` "the epochs of the store are used up".
  - (b) Lô chứa value đó bị rách trong một lần crash: bản ghi bao ngoài bắt đầu ở giữa khối và mất phần đầu, còn khối kế tiếp vẫn còn. Luật chạy lại nhảy tới đầu khối kế tiếp, rơi vào giữa value, và nhận bản ghi bên trong khi `lsn` của nó đúng bằng LSN mong đợi (đoán được, vì LSN tăng đều). Bản ghi đó là một lệnh chưa ai gửi: nó đè hoặc xoá value đã xác nhận của một key bất kỳ.
- **Tái hiện:** `cargo test -p emberkv-sim --test stage3_recover a_record_inside`. Trước khi sửa, cả hai test đều trượt.
- **Bất biến bị vi phạm:** (b) vi phạm INV-1 (lệnh đã trả `OK` mất hiệu lực) và INV-6 (trạng thái của key không ứng với lệnh ghi nào). (a) làm mất đường tới mọi dữ liệu đã xác nhận, nên cũng vi phạm INV-1. INV-10 không bị vi phạm: không khối nào được ghi lại.
- **Nguyên nhân gốc:** `crc` của bản ghi chỉ phủ byte của bản ghi. Nó cho biết các byte còn nguyên, không cho biết shard đã ghi chúng làm bản ghi. Trong khi đó hai chỗ đọc ở đầu khối mà không biết đầu khối có phải ranh giới bản ghi hay không: luật chạy lại sau một vết rách (`formats.md` mục 7.6 bước 3), và việc ghi nhận `epoch` lớn nhất ở đầu mọi khối (`Replay::note_epochs`).
- **Cách sửa:** D-24: `crc` phủ thêm 8 byte thấp của `store_id`, giá trị mà client không biết. Commit sửa mang tiền tố `BUG-1, D-24:`.
- **Test hồi quy:** `a_record_inside_a_value_does_not_use_up_the_epochs` và `a_record_inside_a_torn_value_is_not_replayed` trong `crates/emberkv-sim/tests/stage3_recover.rs`; `a_record_of_another_store_is_bad_crc` trong `crates/emberkv-core/src/record.rs`.
