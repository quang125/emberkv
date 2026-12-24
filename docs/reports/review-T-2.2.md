# Review T-2.2

- **Commit:** `e3167d404f5f0e617ed9a2300e971829f9977a88`
- **Cổng chạy lại:** `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` và `scripts/lint-core.sh` đều qua. Workspace có 73 test đạt, trong đó có 24 test chỉ mục. Lint in `LINT OK`.
- **Kết luận:** CHẶN

## Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | CHẶN | [index.rs:166](crates/emberkv-core/src/index.rs:166) | `Bucket` rộng 64 byte nhưng 4 byte cuối là vùng đệm. `formats.md` mục 5 yêu cầu 32 bit cao của word 7 luôn bằng 0. Hợp đồng và nghiệm thu 3 còn yêu cầu bucket rỗi có đủ 64 byte bằng 0. `is_zero()` và test hiện tại chỉ so sánh các trường. | Trên bản sao, chạy `RUSTC_BOOTSTRAP=1 cargo rustc -p emberkv-core -- -Zprint-type-sizes` để thấy 56 byte slot, 4 byte `next` và 4 byte đệm. LLVM IR của `release` cho thấy `Bucket::ZERO` có 60 byte bằng 0 và 4 byte `undef`. |
| 2 | CHẶN | [index.rs:1292](crates/emberkv-core/src/index.rs:1292) | Test mô hình chưa chứng minh nghiệm thu 6. Nó so toàn bộ nội dung mỗi 4.096 vòng, sau `remove_where` và ở cuối. Một triệu vòng lặp cũng chưa đủ một triệu lần gọi thao tác chỉ mục. | Đếm nhánh mặc định với seed hiện tại. Có 1.865 vòng đi qua nhánh này mà không gọi chỉ mục. Bản thử trong `/tmp` so toàn bộ nội dung sau mỗi vòng đã qua. |
| 3 | CHẶN | [index.rs:555](crates/emberkv-core/src/index.rs:555) | `import_page` có thể đi tới `checked_add(1).expect(...)` khi cần cấp bucket tràn thứ `2^32` và danh sách rỗi đã hết. Đây là nhánh panic trên đường nạp checkpoint. Việc cấp phát hết RAM trước ngưỡng này không được bảo đảm. | Trên bản sao, hạ giới hạn bộ đếm xuống 255 và nạp một chuỗi có `7 × 255 + 1` ô tràn hợp lệ. `import_page` panic với `index overflow area exhausted`. |
| 4 | NÊN SỬA | [index.rs:279](crates/emberkv-core/src/index.rs:279) | Code hiện tại lấp đúng ô rỗng đầu tiên. Bộ test vẫn qua khi đột biến bỏ qua một lỗ trong bucket tràn để chèn vào cuối bucket, làm sai thứ tự duyệt theo `architecture.md` mục 6.1. | Chèn 10 ô cùng tag và nhóm, đánh số `0..9`. Gỡ ô `7`, rồi chèn ô `10`. Commit gốc trả phần đuôi `10, 8, 9`. Đột biến trả `8, 9, 10` và vẫn qua 24 test chỉ mục. |

## Đã kiểm những gì

- Đọc `git log --oneline -5` và `git show` của commit trên. Chạy cổng, thử dữ liệu và cấy đột biến trên các bản sao trong `/tmp`. Worktree vẫn sạch.
- Đối chiếu chữ ký công khai của `Probe`, `Candidates`, `Index` và các hàm trong Hợp đồng. Kiểm bố cục bit của slot 8 byte, phép chọn bucket, vùng chứa 8 ứng viên trước khi dùng `Vec`, và thứ tự duyệt. Nghiệm thu 1, 2, 4 và 5 có test tương ứng. `bump_freq` bão hoà ở 3 và `set_freq` sửa đúng ô.
- Kiểm `used_slots`, `overflow_buckets`, `for_each_slot` và `remove_where`, gồm số bucket chính truyền vào vị từ, số ô bị gỡ và việc nối lại chuỗi khi nhiều bucket tràn liền nhau rỗng. Test riêng lấp đầy hai trang tràn, gỡ bucket ngay trước ranh giới trang, rồi tái dùng bucket đó cho chuỗi khác mà không cấp trang thứ ba. Nghiệm thu 8 qua. Phần toàn byte 0 của nghiệm thu 3 còn vướng phát hiện 1.
- Đo nghiệm thu 7 với 1.000.000 key tự sinh và `ceil(1.000.000 / 7)` bucket chính. `memory_bytes` là 12.862.080 byte, tương đương **12,862080 byte/key**, dưới ngưỡng 13.
- Kiểm nghiệm thu 9 và 10 ở cấp trang, gồm chuỗi ba bucket tràn, trang chính cuối thiếu bucket, thứ tự và số đếm ở word 7, kết quả tra sau khi nạp và ô tràn ghi 0 vẫn được tính vào ranh giới chuỗi. Kiểm thêm 4.096 đầu vào hỏng hoặc ngoài phạm vi. Các ca này đều không panic và số ô đếm được khớp `used_slots`.
- Tám trong chín đột biến độc lập bị test bắt. Chúng đổi bit `freq`, phép chọn trang tràn, bộ lọc nhóm, thứ tự ứng viên khi sang `Vec`, việc trả bucket vào danh sách rỗi, số trả về của `remove_where`, cách tính `memory_bytes` và cách đếm ô tràn bằng 0 khi nạp.
- Đọc D-21 ở commit `97fa663` và soát R4 bằng mắt, gồm kiểu suy luận, phương thức được gọi và macro. Phần chạy của chỉ mục dùng cấu trúc dữ liệu và phép tính thuần. Bộ sinh xác định nằm trong `#[cfg(test)]`. Không phát hiện vi phạm R4.

## Chưa kiểm được

- Nhánh thiếu `scripts/check.sh` và `scripts/sim.sh`, nên chưa chạy được hai cổng này.
- Chưa kiểm INV-7 và INV-8 đến bản ghi thật hoặc qua khôi phục checkpoint đầu-cuối. Bản review này kiểm cấu trúc chỉ mục và dữ liệu trang. Cổng cấu trúc của shard thuộc T-2.6 và đường nạp checkpoint thuộc T-6.3.
- Chưa chạy ở giới hạn thật của bộ đếm bucket tràn. Phát hiện 3 được xác nhận qua đường gọi trên bản sao có giới hạn thu nhỏ.