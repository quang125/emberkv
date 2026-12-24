# Review T-1.1

- **Commit:** `ca40d8abe58c189533f74afccc6f10b1de0df6db`
- **Cổng chạy lại:** `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` và `scripts/lint-core.sh` đều qua. `cargo +nightly miri test -p emberkv-buf` qua 6/6 test.
- **Kết luận:** **ĐẠT**

## Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | NÊN SỬA | [crates/emberkv-buf/src/lib.rs:148](crates/emberkv-buf/src/lib.rs:148) | Test căn lề dùng chính `ALIGN` làm số chia, nên có thể bỏ lọt thay đổi làm mất yêu cầu căn 4096 byte. | Trên bản sao trong `/tmp`, đổi `ALIGN` thành `2048`. `cargo test -p emberkv-buf` vẫn qua 6/6. |
| 2 | NÊN SỬA | [crates/emberkv-buf/src/lib.rs:223](crates/emberkv-buf/src/lib.rs:223) | Test `Debug` dò chuỗi `ff5a`, nên bỏ lọt trường hợp byte thứ 17 được in ở một trường riêng. | Trên bản sao trong `/tmp`, thêm trường `extra` hiển thị `all[16..17]` vào `Debug`. Chuỗi in thêm `extra: 5a` và cả sáu test vẫn qua. |

## Đã kiểm những gì

- Soát cả bốn khối `unsafe` và chú thích `// SAFETY:`. `Layout` kiểm kích thước trước khi cấp phát, hai hàm tạo slice dùng đúng độ dài và mượn theo vòng đời của chủ sở hữu, `Clone` cấp phát vùng riêng, và `Drop` giải phóng bằng đúng `Layout` ban đầu. Miri không báo hành vi không xác định hay rò rỉ trên sáu test.
- Đối chiếu API với hợp đồng T-1.1, `architecture.md` mục 3 và 4.1, `formats.md` mục 1. Kiểm đủ sáu tiêu chí nghiệm thu, gồm cả trường hợp độ dài là bội của `ALIGN` nhưng vượt giới hạn `Layout`. Không thấy đường tràn số hay `panic` do độ dài đầu vào.
- Ghi và đọc lại đúng dữ liệu qua tệp mở với `O_DIRECT` ở ba kích thước 4096, 8192 và 1 048 576 byte. Các phép thử chạy trên bản sao commit trong `/tmp`.

## Chưa kiểm được

- Nhánh này chưa có `scripts/check.sh` và `scripts/sim.sh`, nên chưa chạy được hai script. Bốn lệnh thay thế đã qua như ghi ở trên.
- Nhánh xử lý khi bộ cấp phát hết bộ nhớ chỉ được soát tĩnh.