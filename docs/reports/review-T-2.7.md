# Review T-2.7

- **Commit:** `1a1b73f1f2a5811a322da6c70f3581a6a20e6c9a`
- **Cổng chạy lại:** `cargo fmt --all -- --check` qua. `cargo clippy --workspace --all-targets -- -D warnings` qua. `cargo test --workspace` qua, 33 test gồm 19 test của `emberkv-proto`. `scripts/lint-core.sh` qua (`LINT OK`).
- **Kết luận:** CHẶN

## Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | CHẶN | [lib.rs:193](crates/emberkv-proto/src/lib.rs:193), [lib.rs:375](crates/emberkv-proto/src/lib.rs:375) | Hợp đồng yêu cầu byte `class` bằng `0` cho `HELLO` và `STATS`. Bộ giải mã chấp nhận `1` và trả `Ok` với `Class::Durable`. Bộ mã hoá cũng ghi `1` nếu nhận `Class::Durable` cho hai lệnh này. | Gọi `parse_request` với khung `HELLO` hoặc `STATS` đủ 16 byte, `class = 1`, key và value rỗng. Kết quả là `Frame { frame: Ok(...), consumed: 16 }`. Mã hoá struct tương ứng cho byte ở offset 5 bằng `1`. |
| 2 | CHẶN | [lib.rs:886](crates/emberkv-proto/src/lib.rs:886) | Test nghiệm thu 5 chỉ so `req_id & 0xF000` trong bảng 12 ca lỗi. Sai các bit còn lại vẫn qua test, dù client cần đủ 32 bit để ghép response với request theo INV-22. Bộ giải mã của commit trả đúng ID trong các ca kiểm độc lập. | Trên bản sao trong `/tmp`, xoá 4 bit thấp của `req_id` riêng ở nhánh `opcode` lạ. Cả 19 test hiện có vẫn qua. Test độc lập so đủ 32 bit bắt được sai lệch. |
| 3 | NÊN SỬA | [lib.rs:813](crates/emberkv-proto/src/lib.rs:813) | Test biên trên của response lấy giới hạn từ cùng hằng mà bộ cắt dùng. Đổi sai hằng sẽ dịch cả đầu vào kiểm thử, nên test chưa khoá giới hạn thân khung `65 544` byte theo giao thức. | Trên bản sao trong `/tmp`, đổi `FRAME_RESP_PAYLOAD_MAX` từ `65_536` thành `65_537`. Cả 19 test hiện có vẫn qua. Test độc lập với `frame_len = 65_545` nhận `NeedMore` thay vì `Fatal`. |
| 4 | GHI CHÚ | [lib.rs:224](crates/emberkv-proto/src/lib.rs:224), [lib.rs:297](crates/emberkv-proto/src/lib.rs:297) | Hai bộ giải mã bỏ qua byte dự trữ. `protocol.md` mục 3 và 4 ghi giá trị trên dây bằng `0`. Hợp đồng T-2.7 chưa quy định phải trả gì khi đọc giá trị khác `0`. | Đổi byte dự trữ đầu tiên của một response hợp lệ hoặc của payload `HELLO` hợp lệ thành `1`. `parse_response` vẫn trả `Frame` và `Hello::decode` vẫn trả `Some`. |

## Đã kiểm những gì

- Soát cả chín tiêu chí nghiệm thu, chữ ký và kiểu công khai, mã `Opcode` và `Status`, bố cục little-endian, payload `HELLO` 24 byte và nguồn của các hằng giới hạn trong `emberkv-hash`.
- Soát phần cắt khung của INV-22. Bộ cắt kiểm giới hạn và đủ thân khung trước khi sao chép dữ liệu. Kiểm riêng `NeedMore`, `Fatal`, thứ tự `ERR_BAD_REQUEST` trước `ERR_TOO_LARGE`, `req_id` đầy đủ và `consumed` khi khung kế tiếp nằm liền sau khung lỗi.
- Chạy test có sẵn với 100.000 bộ đệm ngẫu nhiên và test tạm trên 106.288 tổ hợp request. Kiểm thêm cả 256 giá trị byte `status` và các mốc độ dài lấy trực tiếp từ đặc tả. Mọi thử nghiệm và hai bản sao dùng để kiểm độ nhạy của test đều nằm trong `/tmp`.

## Chưa kiểm được

- `scripts/check.sh` và `scripts/sim.sh` chưa có trên nhánh này.
- INV-22 qua TCP từ đầu đến cuối, gồm việc gửi đúng một response và giữ hoặc đóng kết nối, cần lớp điều khiển của T-2.8. Phiên này kiểm đến kết quả trả về của bộ cắt khung.
## Review lại lần 2

- **Commit:** `a197b8e571a21fbce9535bc7d9bda193e63737f4` (`T-2.7: fix review class byte 0 for HELLO/STATS, full req_id checks, literal response limit test`)
- **Cổng chạy lại:** `cargo fmt --all -- --check` qua. `cargo clippy --workspace --all-targets -- -D warnings` qua. `cargo test --workspace` qua 36 test, gồm 22 test của `emberkv-proto`. `scripts/lint-core.sh` qua (`LINT OK`).
- **Kết luận:** ĐẠT

### Phát hiện

Không có.

### Đã kiểm những gì

- **CHẶN #1:** Thử lại với khung `HELLO` và `STATS` đủ 16 byte. Bộ mã hoá ghi `0` ở offset 5 cho cả `Class::Cache` và `Class::Durable`. Bộ giải mã nhận byte nhóm `0` hoặc `1` và trả `Class::Cache`. Mọi byte nhóm từ `2` đến `255` trả `ERR_BAD_REQUEST` với đúng `req_id` và `consumed = 16`. GET, PUT và DELETE giữ nguyên nhóm hợp lệ.
- **CHẶN #2:** Xoá 4 bit thấp của `req_id` riêng ở nhánh opcode lạ trên bản sao. Cả `bad_request_carries_req_id` và `bad_request_checked_before_too_large` đều bắt được sai lệch. Trên commit review, bảng 16 ca kiểm đủ 32 bit của `req_id`, mã lỗi và `consumed`.
- **NÊN SỬA #3:** Đổi `FRAME_RESP_PAYLOAD_MAX` từ `65_536` thành `65_537` trên bản sao. Test mới bắt được sai lệch vì tiền tố `65_545` trả `NeedMore` thay vì `Fatal`. Trên commit review, thân response đủ `65_544` byte được cắt với `consumed = 65_548`.
- Soát toàn bộ crate theo chín tiêu chí nghiệm thu. Bốn test độc lập qua ở cả debug và release, bao phủ 65.536 cặp byte opcode và class, 1.568 ca biên độ dài request và đủ 256 mã status. Đã kiểm thứ tự `ERR_BAD_REQUEST` trước `ERR_TOO_LARGE`, vị trí `Fatal`, tràn số, khung kế tiếp sau lỗi và bố cục little-endian của payload `HELLO`. Test sẵn có với 100.000 bộ đệm ngẫu nhiên cũng qua. Mọi thử nghiệm chạy trong `/tmp`. Worktree vẫn sạch.

### Chưa kiểm được

- Hành vi qua TCP của INV-22 và INV-23, gồm trả đúng một response và giữ hoặc đóng kết nối, cần lớp điều khiển của T-2.8. Phiên này kiểm đến kết quả của bộ cắt khung.
- Nhánh hiện tại chưa có `scripts/check.sh` và `scripts/sim.sh`.