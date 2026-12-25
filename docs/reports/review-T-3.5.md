# Review D-24, D-25, T-3.5 (kèm T-3.6)

- **Commit:** `64f05c0` (BUG-1, D-24), `1a2906a` (D-25), `a482b05` (T-3.5), `9e3ee8f` (T-3.6). Phạm vi `git diff stage/3..task/T-3.5`, đầu nhánh `9e3ee8f`.
- **Cổng chạy lại:** không chạy lại, theo yêu cầu (tác giả đã chạy qua; lần chạy 100.000 seed vẫn đang chạy lúc review).
- **Kết luận:** D-24 ĐẠT. D-25 ĐẠT. T-3.5 ĐẠT. T-3.6 không có phát hiện (spec ghi "không cần review", chỉ đọc lướt). Không có `CHẶN`.

## Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | NÊN SỬA (T-3.5) | [T-3.5-c.patch:3](crates/emberkv-sim/mutants/T-3.5-c.patch:3) | Từ khi có D-25, lỗi cấy `c` phần lớn bị bắt bằng `INV-19` (`Fatal` "the D0 log is damaged" lúc mở lại), nhưng `# expect:` chỉ có `INV-1, INV-6, INV-11`. Cổng 6/6 qua được vì seed trượt đầu tiên (59) tình cờ là `INV-1`. Đổi bất cứ thứ gì làm lệch dòng ngẫu nhiên là cổng có thể trượt dù lỗi vẫn bị bắt. `INV-19` là hệ quả đúng của lỗi cấy: chạy lại nhảy qua các lô đã bền, và D-25 thấy chúng ở phía sau. Theo `sim.md` mục 10: thêm `INV-19` vào `expect` kèm một câu giải thích, không cần `D-n`. | Áp file vá, chạy năm dải seed. `0..1000`: seed 59, `INV-1`. `1000..1100`, `2000..2100`, `3000..3100`, `4000..4100`: seed 1019, 2026, 3011, 4008, đều `INV-19`. Đã chạy. |
| 2 | NÊN SỬA (T-3.5, trước chặng 6) | [runner.rs:1387](crates/emberkv-sim/src/runner.rs:1387) | Bộ mô phỏng không thấy hai lỗi về superblock: (a) lõi ghi đè đúng bản mới nhất thay vì bản kia (trái `formats.md` 8.1); (b) shard sang `Ready` trước khi superblock của lần chạy đã sync. Phép kiểm INV-19 chỉ đòi "có một bản hợp lệ", và bản `format` ghi lúc đầu luôn thoả điều đó. Ở chặng 3 hai lỗi này gần như vô hại, vì superblock chỉ mang `epoch`. Từ chặng 6 nó trỏ tới checkpoint, và lùi về bản cũ là mất dữ liệu. Test có sẵn bắt được cả hai, nên đây là lỗ hổng của mô phỏng, không phải của lõi. Đề xuất cho `Runner`: khi nộp `Write` vào vùng superblock, bản còn lại phải bền, hợp lệ và có `sb_seq` lớn nhất trong các bản đang bền; khi máy sang `Ready`, bản có `sb_seq` lớn nhất phải đã bền. | Mutant `superblock_offset(sb_seq + 1)` ở `recover.rs:573`: `PASS 1000`; 9 test trượt. Mutant gọi `superblock_synced` ngay khi `WriteDone` về: `PASS 1000`; 2 test trượt. |
| 3 | NÊN SỬA (D-24, tài liệu) | [formats.md:290](docs/formats.md:290), [formats.md:66](docs/formats.md:66) | An toàn của D-24 dựa hẳn vào việc client không đoán được `store_id`, nhưng tài liệu chỉ ghi "sinh ngẫu nhiên lúc tạo". `hash_seed` cũng "sinh ngẫu nhiên lúc tạo" và được gửi cho client qua `HELLO`. Nếu lệnh `format` sau này lấy cả hai từ một bộ sinh có hạt giống đoán được, client suy ra được `store_id` và BUG-1 quay lại. Nên ghi vào mục 8.1 và D-24: `store_id` lấy từ nguồn ngẫu nhiên của hệ điều hành, độc lập với `hash_seed`. Hiện chưa có code nào sinh `store_id` ngoài test. | Đọc tài liệu; tìm "ngẫu nhiên", `getrandom`, `urandom` trong `docs/`: không có yêu cầu nào về nguồn. |
| 4 | GHI CHÚ (T-3.5) | [model.rs:376](crates/emberkv-sim/src/model.rs:376) | Một shard trả `ERR_FULL` cho mọi lệnh bền vẫn qua `emberkv-sim --scenario durable-basic`, vì `sim.md` 6.7 luôn cho phép mã này. Chỉ `cargo test` bắt được, nhờ `every_element_of_durable_basic_happens` (36 seed). Vậy lần chạy 5.000 hay 100.000 seed tự nó không chứng minh có lệnh bền nào được xác nhận. Có thể cho CLI in tổng số PUT bền đã `OK`, và đòi số đó khác 0 sau lần mở lại. | `ERR_FULL` luôn luôn: `PASS 1000`. Chỉ từ lần mở thứ hai: `PASS 1000`. Cả hai đều làm test trên và `stage3_recover` trượt. |
| 5 | GHI CHÚ (D-24) | [formats.md:127](docs/formats.md:127) | "8 byte thấp của `store_id`" chưa nói đó là byte nào của trường 16 byte trong superblock. Code lấy 8 byte đầu, tức offset 16 đến 23 của superblock. Nên ghi thẳng con số này. Phần còn lại của mục 6 đủ chính xác để viết lại. | Viết lại CRC bằng Python chỉ theo `formats.md`: khớp mẫu byte `GOLDEN_CACHE` (`0xEAA16A76`). |
| 6 | GHI CHÚ (D-24) | [decisions.md D-24](docs/decisions.md) | Giới hạn "mỗi lần đoán mò trúng với xác suất 2^-32" đúng, nhưng các lần đoán cộng dồn: mỗi đầu khối trong log là một lần đoán, nên value 8 KiB cho tới hai lần, và mọi khối đều được thử ở mỗi lần mở kho (`note_epochs`). Log dài 1 TiB toàn byte của kẻ tấn công cho khoảng 6% khả năng kho không mở được. Từ chặng 6 log được checkpoint cắt ngắn nên con số này nhỏ đi nhiều. Chỉ nên thêm một câu vào D-24. | Tính tay: 2^28 khối chia 2^32. |
| 7 | GHI CHÚ (quy trình) | [STATE.md](docs/STATE.md) | T-3.5 và T-3.6 còn ghi `TODO` dù đã có commit (phải là `REVIEW`). Dòng T-3.4 ghi "phát hiện 1 thành D-24", đúng ra là D-25. T-3.5 sửa `cli.rs`, không có trong "Chạm file" (chỉ thêm một test). | Đọc file. |

## Các điểm đã soát kỹ

- **D-25 không báo oan.** Không tìm được lịch sử hợp lệ nào phá được lập luận:
  - Hai bản ghi cùng `epoch` thuộc một lần chạy. `epoch` mới bền trong superblock trước khi có bản ghi nào mang nó, nên crash lúc đang mở không làm hai lần chạy có bản ghi cùng `epoch`.
  - Mỗi lần chạy để lại nhiều nhất một lô chưa sync. Phần của lô đó trong mỗi segment là một dãy liền nhau, nên không bao giờ có `L` kết thúc giữa khối và `L + 1` ở đầu khối kế. Điều này đúng cả với lô vắt qua hai segment và khi phần đầu của lô mất.
  - Byte cũ trong segment đặt trước, trong segment có `Trim` không tác dụng hay segment dùng lại: mọi cặp thật có `L` đã bền, và mọi lần chạy lại sau đó đều đi qua `L`, nên `L < want`.
  - Bản ghi kết thúc đúng cuối khối bị bỏ qua, tức chỉ có thể bỏ sót, không báo oan.
- **D-25 khi có dấu hiệu:** đọc lại đúng một lần, làm tiếp từ cuối bản ghi được nhận cuối (hoặc từ byte 0 khi segment chưa vào chuỗi). `Write` và `Trim` đầu tiên chỉ có ở `end_replay` và `superblock_synced`, đều sau phép kiểm. Các trường hợp bỏ sót đúng như D-25 đã ghi; không thấy loại nào khác trong phạm vi lỗi của nó.
- **D-24:** mọi `encode`, `decode`, `walk_segment` trong lõi nhận `RecordCrc` từ `SegTab` hoặc `Replay`, cả hai dựng từ cùng `short_store_id(&sb)`. Segment RAM dùng chung `SegTab::append`. `set_home` kiểm rồi tính lại bằng cùng giá trị. `check_quick` không tính CRC, đúng `sim.md` 6.4. Chi phí là chép 4 byte trạng thái cho mỗi bản ghi. `store_id` không có trong `HELLO`, `STATS`, trả lời lỗi hay lý do `Fatal`. Việc giữ `ver = 1` trái mục 10 của `formats.md` nhưng D-24 đã nêu và được duyệt.
- **SimDisk** khớp `sim.md` mục 3: `Sync` chỉ phủ lần ghi hoàn tất trước lúc nộp; mỗi lần ghi chưa bền nhận độc lập một trong bốn số phận, cắt ở 512 byte; `trim_noop` chỉ gỡ dấu INV-10.
- **Runner và Checker:** sau mỗi lần mở lại, `check_invariants` chạy rồi GET **mọi** key của cả hai nhóm, so theo 6.2. Kho không mở được, dừng hoặc treo lúc mở lại đều là `INV-19`. Crash rơi vào lúc đang mở và đang quan sát cũng được sinh ra.
- **Lỗi cấy của tác giả** (năm dải seed mỗi lỗi): `a` ra `INV-17`, `b` ra `INV-10`, `d` ra `INV-18`, `e` ra `INV-11` ở mọi dải; `f` ra `INV-11` ở bốn dải và lọt ở dải `4000..4100` (100 seed), nên cần nhiều seed như spec đã cảnh báo. Tất cả đúng nguyên nhân. `c`: xem phát hiện 1.

## Đã kiểm những gì

16 mutant tự viết, mỗi cái tới 1.000 seed `durable-basic`:

| Mutant | Kết quả mô phỏng | Test có sẵn |
|---|---|---|
| Trả `OK` cho DELETE bền sau `WriteDone`, trước `Sync` | `INV-1`, seed 9 | |
| Lô vắt hai segment: `Sync` chỉ chờ lần ghi cuối | `INV-17`, seed 3 | |
| Sau mở lại, ghi tiếp vào khối bền cuối cùng | `INV-17`, seed 0 | |
| `next_lsn` thấp hơn 1 sau lô rách | `INV-11`, seed 1 | |
| PUT đã hết hạn khi chạy lại không gỡ bản cũ | `INV-1`, seed 0 | |
| DELETE của lần chạy cũ bị bỏ qua khi chạy lại | `INV-1`, seed 0 | |
| `prev_epoch` về 0 khi sang segment kế | `INV-11`, seed 17 | |
| `ERR_FULL` sau khi đã nối bản ghi | `INV-17`, seed 29 | |
| `Trim` segment đặt trước, phát muộn ở `SyncDone` đầu tiên | `INV-18`, seed 1 | |
| D-25 báo với mọi bản ghi có `lsn > want` | `INV-19`, seed 0 | |
| **Ghi đè nhầm bản superblock** | **sống, `PASS 1000`** | bắt được (9 test) |
| **`Ready` trước `Sync` của superblock** | **sống, `PASS 1000`** | bắt được (2 test) |
| **`ERR_FULL` cho mọi lệnh bền** | **sống, `PASS 1000`** | bắt được |
| **`ERR_FULL` cho lệnh bền từ lần mở thứ hai** | **sống, `PASS 1000`** | bắt được |
| Tắt phép kiểm D-25 | sống, đúng dự kiến (`sim.md` mục 9: đĩa giả không hỏng dữ liệu bền) | bắt được (3 test ở `stage3_recover`) |
| `Trim` segment đặt trước ngay lúc `Ready` | sống, tương đương: lúc đó chưa có gì được ghi vào nó | bắt được (1 test) |

Ô trống ở cột cuối: không chạy, vì mô phỏng đã bắt.

## Chưa kiểm được

- Không viết bộ ngẫu nhiên riêng cho D-25. Kết luận "không báo oan" dựa trên lập luận ở trên và trên các lần chạy `durable-basic` không có `Fatal`: 100 seed trên code gốc, và cùng 1.000 seed trên ba mutant superblock và `Trim` còn sống, với phép kiểm còn bật.
- Tương tác của D-25 với checkpoint, bộ dọn và bản chép D1, D2: chỉ suy luận trên tài liệu, chưa có code. Cần soát lại ở chặng 6 và 7.
- Superblock mới nhất hỏng thật làm `epoch` bị dùng lại (giới hạn D-25 đã nêu): không thử.
- Trong lúc review, một test chạy trên mutant `ERR_FULL` của tôi chiếm tới khoảng 6 GB RAM; cùng lúc đó WSL không nhận kết nối mới trong khoảng mười phút. Đã dừng đúng tiến trình đó. Tiến trình mô phỏng 100.000 seed vẫn chạy sau đó, nhưng có thể bị chậm.
