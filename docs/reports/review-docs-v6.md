# Review commit 9410845, phần code (lần 1)

**Kết luận: ĐẠT**

Không có phát hiện mức CHẶN. Code đúng spec ở mọi trường hợp đã thử. Bốn phát hiện NÊN SỬA gồm ba chỗ test chưa giữ được hành vi mà code đang làm đúng, và một trường hợp `Debug` vượt 300 ký tự.

## Phát hiện

| Mức | file:line | Vấn đề | Cách tái hiện |
|---|---|---|---|
| NÊN SỬA | `crates/emberkv-core/src/api.rs:287` | T-1.4 viết chuỗi của một `Event` hay `Action` "luôn ngắn hơn 300 ký tự", nhưng `Debug` của `Action::Fatal` in trọn `reason`, không có giới hạn. Không xếp CHẶN vì: hợp đồng chỉ nêu cách làm cho `Op` và `Response`; nghiệm thu 5 đạt; mọi `reason` hiện có trong repo đều ngắn; và `Fatal` là `Action` nên không vào vết của `Runner`. Cách sửa: cắt `reason` trong `Debug` (`Runner` lấy `reason` trực tiếp nên báo cáo trượt không mất gì), hoặc ghi ngoại lệ vào spec. | `format!("{:?}", Action::Fatal { reason: "r".repeat(400) })` dài 420 ký tự. 100 ký tự `\u{1}` cho 520 ký tự, vì bị escape. |
| NÊN SỬA | `crates/emberkv-sim/src/checker.rs:339`, `:356` | Không test nào giữ việc `after_step` vẫn đếm bước khi máy `Booting` hoặc `Stopped`. Comment ở dòng 356 nói "the step count kept running meanwhile", nhưng mỗi pha chạy 8 bước với `check_every = 4`, nên đếm hay không cho cùng kết quả. | Đột biến: thêm `if !checkable(m) { return Ok(()); }` trước `self.steps += 1`. Cả workspace vẫn xanh. Sửa: cho pha `Booting` chạy số bước không phải bội của chu kỳ, ví dụ 6. |
| NÊN SỬA | `crates/emberkv-core/src/api.rs:126` | `Debug` viết tay của `Response` có thể ghi sai tên mã lỗi mà không test nào biết. Trước đây derive bảo đảm điều này. Test của `toy.rs` so chuỗi `Debug` ở cả hai vế, nên cũng không thấy. | Đột biến: `ErrFull` in `"ErrTooLarge"`, hoặc `NotFound` in `"Ok"`. Cả hai sống sót. Sửa: một test liệt kê mọi biến thể với chuỗi mong đợi. |
| NÊN SỬA | `crates/emberkv-sim/src/model.rs:801` | Không test nào giữ phép so độ dài value, trong khi spec đòi so cả độ dài lẫn CRC32C. | Đột biến: bỏ dòng `p.value_len == value.len()`. Cả workspace vẫn xanh. Test có thể dựng: nối vào value 4 byte được tính sao cho CRC không đổi. Tôi đã dựng cặp 28 và 32 byte như vậy; code hiện tại báo đúng `INV-2`. |
| GHI CHÚ | `crates/emberkv-sim/src/harness.rs:122` | `action_log` giờ chỉ có độ dài và 16 byte đầu của value. Hai trả lời khác nhau từ byte 17 cho cùng một dòng. Test hiện có không bị ảnh hưởng, nhưng test sau này không nên dùng log để so nội dung hay tính tất định; hãy dùng `take_replies` hoặc `Action::digest`. Nên ghi điều này vào comment. | Đọc code. |
| GHI CHÚ | `crates/emberkv-sim/src/runner.rs:82` | T-1.8 kể "key" rồi mới tới "độ dài và 16 byte đầu của value". Vết cắt cả key ở 16 byte. Cắt là cần thiết để dưới 300 ký tự (key 255 byte dạng hex đã là 510), và key của workload hiện dài 8 hoặc 11 byte nên hiện đủ. Kịch bản nào dùng key dài có chung 16 byte đầu thì vết không phân biệt được. | Đọc code và `workload.rs`. |
| GHI CHÚ | `crates/emberkv-core/src/api.rs:451`, `:468` | Comment của `DiskView` chỉ nhắc `check_invariants`, giờ `check_quick` cũng nhận nó. Comment của `check_quick` không nói chuỗi lỗi phải bắt đầu bằng ID bất biến, dù `Checker` dựa vào điều đó. | Đọc code. |

## Đã kiểm

**Cổng.**
- `scripts/check.sh`: `CHECK OK` (fmt, clippy `-D warnings`, test, lint-core).
- `scripts/sim.sh quick`: `SIM OK 0`. Ở commit này script chỉ chạy `--regressions` và danh sách rỗng, nên kết quả này không chứng minh gì về seed.
- Bù lại, tôi chạy `run_seed` cho seed 0 đến 299 của `toy` trên cả 9410845 và e40064a: 300 seed đều qua, digest giống hệt nhau.

**Độ dài chuỗi, với giá trị số lớn nhất.**
- `Event` dài nhất là PUT: 226 ký tự với key 255 và value 8 192 byte.
- `Action` dài nhất, trừ `Fatal`, là `Write` với `IoBuf::Shared`: 196 ký tự. `Reply` mang `Value`: 124. `Read`: 86.
- Dòng vết dài nhất tính ra 287 ký tự, kể cả `step=`, `t=` ở mức `u64::MAX` và `bad: false`. Đây là phép cộng từ số đo trên; test có sẵn chạy với `step` là `u32::MAX`.

**CRC32C.**
- So với bản tính từng bit tự viết và crate `crc32c`: mọi độ dài 0 đến 130 ở 9 vị trí bắt đầu, và gần 1,4 triệu cách chia làm ba phần.
- So với bản tính từng bit: thông điệp một bit bật, độ dài 255, 4096, 8192, 8205 (lấy mẫu vị trí bit).
- Không có `unsafe`. Tốc độ bản release: khoảng 2 300 MB/s, bản cũ 540 MB/s (đo một lần).

**`after_step`.** So với cách tính độc lập qua 20 000 bước, với 9 độ dài `Booting` và 6 giá trị `check_every` (1, 7, 64, 256, 4096, 5000), có đoạn `Stopped`, `Booting` lại và `Draining`. Số lần gọi đúng ở mọi bước. Bước trùng hai chu kỳ chỉ gọi `check_invariants`.

**Đột biến.** 26 đột biến, 22 bị bắt. Bốn cái sống sót nằm ở ba dòng NÊN SỬA về test ở trên. Các nhóm bị bắt: bảng và vòng lặp CRC; gọi cả hai hàm ở bước trùng; bỏ bản đầy đủ; bỏ bản nhẹ; kiểm khi `Booting`; bản mặc định của `check_quick`; cỡ 16 byte; `ttl_s`; `bad`; đổi chỗ key và value; bỏ CRC hoặc key trong `Model`; `check_every` không lấy từ kịch bản.

**Đọc và đối chiếu.**
- `[profile.dev] opt-level = 1` có, phần release giữ nguyên.
- Các hằng mới và hằng đổi giá trị khớp `formats.md` mục 1.
- `Model` không còn giữ value ở chỗ nào.
- `Runner` chỉ đổi sự kiện ra chuỗi khi trượt.
- `Harness` không gọi hàm kiểm nào, trước và sau commit đều vậy.
- Nghiệm thu 9 mới của T-1.8 đã có test sẵn: `shutdown_drains_then_stops` trong `toy.rs`.
- R4: phần thêm vào lõi chỉ là hằng, `Debug` và một hàm mặc định.
- Báo cáo trượt: thông báo của `Model` không đổi; vết vẫn có loại, kết nối, số request, nhóm, TTL, cờ `bad` và chữ ký của value (8 byte đầu).

## Không kiểm được

- `check_quick` bản riêng của `Shard`: thuộc T-2.6, chưa có ở commit này.
- `check_every = 256` cho các kịch bản từ `cold-read`: chưa có kịch bản nào như vậy.
- Dòng `FAIL` và phần in vết ra màn hình: thuộc T-1.10. Tôi chỉ kiểm `Failure::trace`.
- Crash, mở lại và năm lỗi cấy của kho đồ chơi: thuộc T-1.9.
- Hai value cùng độ dài và cùng CRC32C nhưng khác nội dung sẽ không bị phát hiện. Spec đã chấp nhận điều này.
- Không soát phần `docs/` của commit, và không soát các nhánh `task/*` khác.
