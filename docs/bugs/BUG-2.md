# BUG-2: `format --force` xoá file mới đang bị khoá khi file cũ bị thay trong lúc chờ khoá (TOCTOU)

- **Trạng thái:** ĐÃ SỬA
- **Mức:** CHẶN (người review đề xuất vì vi phạm `docs/architecture.md` mục 17 và xoá file đang bị tiến trình khác khoá, chờ người xác nhận)
- **Phát hiện bởi:** người review độc lập trong `docs/reports/review-T-4.6.md` (phát hiện 1)
- **Hiện tượng:** Khi chạy `emberkv-server format --force`, nếu trong lúc tiến trình đang chờ `try_lock` trên inode 1, đường dẫn `shard-000.dat` bị thay bằng inode 2 đang được một tiến trình khác giữ khoá độc quyền, thì ngay khi khoá trên inode 1 được nhả, `format --force` vẫn xoá inode 2 và tạo kho mới đè lên, thoát với mã 0.
- **Tái hiện:** `cargo test -p emberkv-server --test store force_refuses_when_the_file_is_replaced_and_locked_while_it_waits`. Trước khi sửa, test trượt: `format --force` thoát mã 0 và xoá inode 2 dù inode 2 đang bị khoá.
- **Bất biến bị vi phạm:** Vi phạm yêu cầu khoá độc quyền ở `docs/architecture.md` mục 17 ("`format --force` cũng phải lấy được khoá của file cũ trước khi xoá nó") và Hợp đồng T-4.6 bước 3 ("không được thì báo kho đang được dùng, mã 1, không xoá gì. Khoá được hết thì mới xoá"). Có thể làm mất file của một kho mới đang chạy.
- **Nguyên nhân gốc:** `lock_and_remove` mở từng file cũ, chờ `try_lock` trên file descriptor đó rồi gọi thẳng `fs::remove_file(&path)` mà không kiểm lại `(dev, ino)` của file đang giữ khoá có còn khớp với đường dẫn `path` hay không (khác với `lock_and_read` đã kiểm bằng `same_file`).
- **Cách sửa:** Sau khi `try_lock` thành công trong `lock_and_remove`, so `(dev, ino)` của file đang mở với đường dẫn `path`; nếu khác thì thử mở và khoá lại từ đầu trong cùng hạn `RETRY_FOR`. Hết hạn thì báo kho đang được dùng (`"in use"`), thoát mã 1, không xoá gì. Mọi file cũ đều được khoá và kiểm khớp trước khi xoá file đầu tiên.
- **Test hồi quy:** `force_refuses_when_the_file_is_replaced_and_locked_while_it_waits` trong `crates/emberkv-server/tests/store.rs`.
