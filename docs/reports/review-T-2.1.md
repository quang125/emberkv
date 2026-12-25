# Review T-2.1

- **Commit:** `1d27f0e4b2a4044f66254fabd39f0cc7792edfa7`
- **Cổng chạy lại:** `cargo fmt --all -- --check` và `cargo clippy --workspace --all-targets -- -D warnings` qua. `cargo test --workspace` qua 90 test, gồm 41 test của `record`. `scripts/lint-core.sh` in `LINT OK`.
- **Kết luận:** CHẶN

## Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | CHẶN | [record.rs:452](crates/emberkv-core/src/record.rs:452) | `Stopped.offset` trỏ vào vùng đệm 0 nếu bản ghi kế tiếp nằm ở khối sau. Hợp đồng và nghiệm thu 9 yêu cầu offset của bản ghi kế tiếp chưa thăm. Test hiện đặt các bản ghi liền nhau. | Đặt ba bản ghi 40 byte ở `64`, `104` và `4096`, để vùng giữa bằng 0. Cho callback trả `false` ở lần gọi thứ hai. Kết quả là `Stopped { offset: 144 }`. Offset yêu cầu là `4096`. Gọi lại từ `144` vẫn thăm được bản ghi thứ ba. |
| 2 | CHẶN | [record.rs:152](crates/emberkv-core/src/record.rs:152) | `encode` tạo các tổ hợp trường trái `formats.md` mục 6. Bản sao nóng chỉ có ở nhóm bền, bản ghi cache dùng LSN 0 và bản ghi xoá có value rỗng. Test round-trip hiện coi cả các tổ hợp sai này là hợp lệ. | Mã hoá rồi giải mã ba trường hợp: cache có `home` hợp lệ, cache có `lsn = 1`, và bản ghi xoá có `value = b"x"`. Cả ba lần `decode` đều trả `Ok`. |
| 3 | CHẶN | [record.rs:220](crates/emberkv-core/src/record.rs:220) | `decode` kiểm địa chỉ `home` trước CRC. Hợp đồng quy định trả `BadCrc` khi các phép kiểm đứng trước nó đã qua và CRC sai. | Lấy mẫu `GOLDEN_HOT`, lật bit thấp nhất của byte `37` và giữ nguyên CRC. Các phép kiểm độ dài, phiên bản, cờ và công thức đều qua. Kết quả thực tế là `BadLimits` thay vì `BadCrc`. |
| 4 | NÊN SỬA | [record.rs:417](crates/emberkv-core/src/record.rs:417) | Bộ test chưa khoá ranh giới `SEG_SIZE` khi lát cắt đầu vào chứa cả byte của segment sau. | Bỏ `.min(SEG_SIZE)` trên bản sao. Cả 70 test của lõi vẫn qua. Với lát cắt dài `SEG_SIZE + BLOCK` có bản ghi hợp lệ ở đúng `SEG_SIZE`, bản đột biến đi sang segment sau. |
| 5 | NÊN SỬA | [record.rs:204](crates/emberkv-core/src/record.rs:204) | Bộ test chưa khoá thứ tự giữa `BadVersion` và `BadReserved` của bản ghi. | Đổi chỗ hai phép kiểm trên bản sao. Cả 70 test của lõi vẫn qua. Khi `ver = 2` và bit 7 của `flags` cùng bật, bản gốc trả `BadVersion`, còn bản đột biến trả `BadReserved`. |
| 6 | NÊN SỬA | [record.rs:232](crates/emberkv-core/src/record.rs:232) | Các phép cộng tính `val_at` và điểm cuối value dùng `+` trực tiếp. `PROCESS.md` mục 6 yêu cầu phép toán có kiểm tràn cho độ dài và offset. Các giới hạn hiện tại giữ những phép cộng này trong miền an toàn. | Theo đường `decode` sau khi kiểm giới hạn key và value, đối chiếu `key_at + key_len` và `val_at + val_len` với quy tắc ở mục 6. |

## Đã kiểm những gì

- Đọc `git log --oneline -5` và diff của commit. Đối chiếu API công khai, trait, công thức độ dài, đệm 0, sentinel `next_seg`, bảng mã stream và thứ tự báo lỗi của hai bộ giải mã.
- Đối chiếu cả chín tiêu chí với test. Tiêu chí 1, 2, 3, 4, 6, 7 và 8 có test tương ứng, gồm các cỡ biên, `set_home`, lật từng bit và 100.000 bộ đệm ngẫu nhiên với seed cố định. Tiêu chí 5 được kiểm bằng các ca nhảy khối, bỏ qua vùng 0 và dừng ở bản ghi hỏng đầu tiên. Ca dừng trước vùng đệm của tiêu chí 9 tái hiện phát hiện 1 ở cả bản debug và release.
- Dựng độc lập ba mẫu bản ghi và hai mẫu phần đầu segment bằng Python theo `formats.md`. Cả năm mẫu khớp từng byte. CRC32C của bản ghi phủ từ byte 4 tới hết `total_len`, gồm phần đệm. CRC32C của phần đầu segment phủ byte 0 đến 59.
- Kiểm bản ghi kết thúc đúng `SEG_SIZE`, bản ghi vượt ranh giới dù lát cắt còn byte, `total_len = u32::MAX - 7` và offset bắt đầu gần `u32::MAX`. Không gặp panic hay tràn số trên các đường đọc đã thử.
- Thử sáu đột biến trên bản sao. Test bắt được bốn đột biến ở điểm bắt đầu CRC, `epoch` của phần đầu segment, byte dự trữ và bước nhảy qua vùng 0. Hai đột biến còn lọt được ghi ở phát hiện 4 và 5.
- Kiểm R4 bằng mắt theo D-21, đọc từ commit `97fa663`. Đã lần theo các lời gọi CRC, chuyển kiểu, tra địa chỉ, tra stream và các macro trong phần chạy. Không thấy I/O, đồng hồ, nguồn ngẫu nhiên, luồng, `HashMap`, `HashSet` hay `unsafe`. Bộ sinh dữ liệu xác định nằm trong `#[cfg(test)]`. Mọi thử nghiệm chạy trong `/tmp`. Worktree sạch sau review.

## Chưa kiểm được

- `scripts/check.sh` và `scripts/sim.sh quick` chưa chạy được vì nhánh thiếu cả hai script.
- INV-7 mới được kiểm ở lớp giải mã và duyệt bản ghi. Phần đối chiếu ô chỉ mục với bản ghi, bucket, tag, nhóm và trạng thái segment thuộc T-2.6.
## Review lại lần 2

- **Commit:** `220039001f2772d32698db981d21588312b20255` (`T-2.1: fix review Stopped skips zero runs, section 6 combinations, unlisted checks after CRC`)
- **Cổng chạy lại:** `cargo fmt --all -- --check` qua, `cargo clippy --workspace --all-targets -- -D warnings` qua, `cargo test --workspace` qua 99 test (50 test của `record`), `scripts/lint-core.sh` in `LINT OK`.
- **Kết luận:** ĐẠT

### Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | NÊN SỬA | [record.rs:224](crates/emberkv-core/src/record.rs:224) | Bộ test chưa khoá thứ tự giữa `TooShort` do thiếu byte so với `total_len` và `BadVersion`. | Trên bản sao, đưa phép kiểm `ver` lên ngay trước phép lấy `buf[..total_len]`. Cả 79 test lõi vẫn qua. Với bản ghi có `total_len = 48`, `ver = 2`, lát cắt dài 40 byte và `max_len = 48`, HEAD trả `TooShort`, còn bản đột biến trả `BadVersion`. |
| 2 | NÊN SỬA | [record.rs:189](crates/emberkv-core/src/record.rs:189) | Hai phép cộng trong `decode` được nêu ở review trước đã dùng `checked_add`. Các phép tính điểm cuối key và value trong `encode` vẫn dùng `+` trực tiếp. `PROCESS.md` mục 6 yêu cầu kiểm tràn khi tính độ dài và offset. Giới hạn key và value hiện tại giữ các phép cộng này trong miền an toàn. | Lần theo `pos + key_len`, `pos += key_len` và `pos + val_len` trong `encode`, rồi đối chiếu mục 6. |
| 3 | NÊN SỬA | [record.rs:128](crates/emberkv-core/src/record.rs:128), [record.rs:215](crates/emberkv-core/src/record.rs:215) | Tài liệu công khai của `encode` và `decode` liên kết tới hàm riêng tư `combination_ok`, gây cảnh báo khi tạo tài liệu công khai. | `RUSTDOCFLAGS='-D warnings' cargo doc -p emberkv-core --no-deps` qua ở `3e4948b` và trượt ở HEAD với hai lỗi `rustdoc::private_intra_doc_links`. |

### Đã kiểm những gì

- Đọc `git log --oneline 3e4948b..HEAD`, `git show` của commit sửa và toàn bộ phần triển khai T-2.1. Đối chiếu API, kiểu dữ liệu và cả chín tiêu chí nghiệm thu với spec. `docs/STATE.md` trên nhánh ghi chặng 0, nên phạm vi review lấy theo spec T-2.1 đã duyệt mà yêu cầu chỉ định.
- Tái hiện cả ba phát hiện **CHẶN** trên `3e4948b`. Ở HEAD, callback dừng sau đúng hai lần gọi và tiếp tục từ offset `4096`. `encode` panic với đúng ba tổ hợp trường mà người điều phối nêu. `decode` trả `BadLimits` khi CRC đúng và `BadCrc` khi CRC sai. Ca lật byte `37` của `GOLDEN_HOT` cũng trả `BadCrc`.
- Cấy lại hai lỗi độ nhạy từ review trước. Bỏ giới hạn `SEG_SIZE` hoặc đảo `BadVersion` với `BadReserved` đều lọt qua 70 test lõi cũ. Bộ test hiện tại bắt được cả hai và bắt được 11 trong 12 đột biến đã thử trên HEAD. Đột biến còn lọt được ghi ở phát hiện 1.
- Dựng độc lập ba mẫu bản ghi và hai mẫu đầu segment, khớp từng byte. Đối chiếu đủ 256 mã stream với bảng 7.2, thử ma trận tổ hợp cờ, LSN và value, đồng thời chạy chín test đối chiếu độc lập ở cả debug và release. Soát R4 bằng mắt theo D-21, lần theo các lời gọi và macro trên đường chạy. Mọi thử nghiệm chạy trong `/tmp`. Worktree sạch sau review.

### Chưa kiểm được

- `scripts/check.sh` và `scripts/sim.sh quick` vắng trên nhánh. Bốn lệnh cổng được yêu cầu đã chạy trực tiếp.
- Phần INV-7 đối chiếu ô chỉ mục, bucket, tag, nhóm và trạng thái segment thuộc T-2.6. Lần này đã kiểm phần giải mã và duyệt bản ghi của T-2.1.