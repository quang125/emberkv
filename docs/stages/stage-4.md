# Chặng 4: Đường đọc SSD và đĩa thật

Trạng thái spec: NHÁP. Khi mở chặng, agent viết thêm "Chạm file" và "Hợp đồng" cho từng việc (`process/PROCESS.md` mục 5).

## Mục tiêu

Dữ liệu nhóm bền được phép lớn hơn RAM, và kho chạy trên file thật. Ảnh của segment D0 bị đẩy khỏi RAM; GET một key nguội tốn đúng một lần đọc SSD khi lần đọc không hỏng; bản ghi bền được đọc lại nhiều thì có bản sao nóng trong RAM.

## Phạm vi

- Làm: GET nguội, đọc xác minh cho lệnh bền và cho chạy lại D0, quy tắc đọc lại một lần khi một lần đọc hỏng, đẩy ảnh D0, bản sao nóng (chỉ cho nhóm bền), quy tắc việc nền tránh ô đang bị khoá, I/O file trong `emberkv-uring`, `emberkv-server format` và `run` trên file, tiêm lỗi đọc trong mô phỏng.
- Không làm: dòng cache trên SSD (bản ghi cache vẫn bị bỏ khi rời RAM), checkpoint, bộ dọn, nhiều shard.

Các bộ đếm ghi "Từ chặng 4" trong bảng ở `architecture.md` mục 19 được thêm ở chặng này, trong việc đầu tiên dùng tới chúng.

Hai giới hạn tạm của chặng 3 được gỡ ở chặng này.

Test cần đĩa giả đặt ở `crates/emberkv-sim/tests/` và dùng `Harness`. Trong các nghiệm thu dưới đây, "đĩa giả dựng tay" nghĩa là test ghi thẳng byte vào đĩa giả bằng `SimDisk::poke` (`sim.md` mục 3), hoặc tự đưa một `ReadDone` mang lỗi vào máy. Phải làm vậy vì lỗi đọc do bộ mô phỏng tiêm là thoáng qua, không tạo được hai lần đọc hỏng liên tiếp.

Test lặp nhiều vòng trên file thật hoặc tiến trình thật (T-4.5 nghiệm thu 6 và 8, T-4.6 nghiệm thu 3) có hai bản. Bản ngắn, tối đa 5 vòng, chạy trong `cargo test`. Bản đủ số vòng là một test có `#[ignore]`, chạy bằng `cargo test --release -p <crate> -- --ignored <tên test>`; dòng kết quả được dán vào báo cáo việc. `scripts/check.sh` chạy trước mỗi commit, nên không được mất hàng phút vì các vòng lặp này. Các chặng sau theo cùng cách.

## Việc

### T-4.1 GET nguội

- **Mục tiêu:** GET một key có bản ghi chỉ nằm trên SSD.
- **Đọc trước:** `architecture.md` mục 6.3, 9.1 (bước 4 đến 9), 9.5, 18.
- **Nghiệm thu:**
  1. GET một key nguội phát đúng một `Read`, độ dài `(span + 1) × BLOCK`, bắt đầu ở khối chứa bản ghi. `ssd_reads_get` và `hit_ssd_durable` tăng 1.
  2. Bản ghi vắt qua hai, ba, bốn khối vẫn chỉ tốn một `Read`.
  3. GET key không tồn tại nhưng trùng tag với một ô nguội: một `Read`, rồi `NOT_FOUND`.
  4. Hai key khác nhau trùng (bucket, tag), cả hai nguội: GET mỗi key trả đúng value của nó.
  5. Lệnh trên cùng khoá tới trong lúc `Read` đang chờ thì xếp hàng và chạy đúng thứ tự.
  6. Dựng tình huống việc nền (đẩy khỏi RAM) chạy trong lúc `Read` của một GET nguội đang chờ, trên một bản ghi cùng khoá: ô không đổi cho tới khi GET trả lời; segment bị giữ lại rồi được giải phóng ở tick sau. Test đặt ô nguội và bản ghi cùng khoá bằng tay, vì ở việc này ảnh D0 chưa bị đẩy.
  7. Bản ghi đọc lên bị hỏng: `Read` được phát lại đúng một lần và `read_retries` tăng 1. Lần đọc lại lành thì GET trả đúng value và `err_corrupt` không tăng. Lần đọc lại vẫn hỏng (đĩa giả dựng tay): `err_corrupt` tăng 1, ô của ứng viên đó giữ nguyên, và GET xét tiếp các ứng viên còn lại; có ứng viên khớp key thì trả value của nó; không ứng viên nào khớp thì trả `ERR_CORRUPT`. Shard chạy tiếp.
  8. `ReadDone` mang lỗi: đọc lại đúng một lần như ở nghiệm thu 7. Lần đọc lại vẫn lỗi (đĩa giả dựng tay): `err_read` tăng 1, và GET đi tiếp như với một bản ghi hỏng (xét các ứng viên còn lại; không ứng viên nào khớp thì `ERR_CORRUPT`).
- **Bất biến liên quan:** INV-2, INV-3, INV-5, INV-22, INV-23, INV-24.
- **Review:** bắt buộc.

### T-4.2 Đọc xác minh cho lệnh bền và cho chạy lại

- **Mục tiêu:** PUT và DELETE bền trên key nguội tìm đúng bản cũ mà không làm chậm lời xác nhận.
- **Đọc trước:** `architecture.md` mục 6.2, 9.3, 9.4, 13.2 (bước 3, 4), 18; `formats.md` mục 7.6.
- **Nghiệm thu:**
  1. PUT bền đè một key nguội: `Read` xác minh được phát trước khi commit xong; `Reply` tới sau cả `SyncDone` lẫn `ReadDone`. `ssd_reads_verify` tăng 1.
  2. Sau lệnh đó chỉ còn một ô cho key, trỏ tới bản mới.
  3. PUT bền một key mới trùng tag với một key bền nguội khác: sau lệnh, cả hai key đều GET được.
  4. DELETE bền một key nguội: ô bị gỡ; key trùng tag không bị ảnh hưởng.
  5. Chạy lại D0 trên một kho có ảnh bị bỏ: số `Read` xác minh đồng thời không vượt `REPLAY_READS_MAX`; kết quả đúng như khi mọi thứ nằm trong RAM; `recover_verify_reads` bằng số lần đọc xác minh đã phát.
  6. Lần đọc xác minh cho ra bản ghi hỏng hoặc `ReadDone` mang lỗi: đọc lại đúng một lần, `read_retries` tăng 1. Lần đọc lại lành thì xác minh đi tiếp như thường. Lần đọc lại vẫn hỏng (đĩa giả dựng tay): ứng viên đó được coi là bản cũ của key, nên ở bước cài đặt ô của nó bị thay (PUT) hoặc gỡ (DELETE); `err_corrupt` tăng 1; lệnh vẫn trả `OK`; sau lệnh không ô nào còn trỏ tới ứng viên đó, và key có đúng một ô (PUT) hoặc không còn ô nào (DELETE). Cùng quy tắc cho đọc xác minh khi chạy lại D0.
  7. Mọi lần đọc lúc khởi động (superblock, segment D0) theo quy tắc đọc lại một lần. Test: lần đọc đầu tiên của một segment D0 ở giữa chuỗi trả về bộ đệm bị lật một bit; sau khi mở xong, mọi lệnh đã xác nhận còn đủ và `read_retries` bằng 1. `ReadDone` của một segment D0 vẫn mang lỗi sau khi đã đọc lại: `Fatal`. Bản ghi vẫn không hợp lệ sau khi đã đọc lại được xử lý theo `formats.md` mục 7.6. Superblock vẫn hỏng sau khi đã đọc lại: dùng bản còn lại; cả hai hỏng thì `Fatal`.
- **Bất biến liên quan:** INV-1, INV-6, INV-8, INV-18, INV-24.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-4.1.

### T-4.3 Đẩy ảnh D0 và bản sao nóng

- **Mục tiêu:** RAM chỉ giữ ảnh D0 gần đây và các bản ghi đang được đọc.
- **Đọc trước:** `architecture.md` mục 6.3, 8.1, 8.3 (bảng ảnh D0), 8.4, 9.1 (bước 8), 9.3 (bước 4), 10.3; `formats.md` mục 6 (`home`); `sim.md` mục 6.4; `invariants.md` INV-7, INV-8, INV-9, INV-24.
- **Nghiệm thu:**
  1. Segment D0 đã bền hết vào hàng vùng mới; khi bị đẩy, ảnh bị bỏ và không có `Write` nào.
  2. Bản ghi còn sống trong ảnh bị đẩy có `freq >= 2` được chép thành bản sao nóng với `home` đúng; ô trỏ sang bản sao, `freq` bằng 1.
  3. Key bền nguội có `freq = 0` được GET hai lần: lần hai tạo bản sao nóng; lần ba không phát `Read`.
  4. Bản sao nóng không được đọc nữa bị đẩy: ô trỏ về `home`; GET sau đó phát một `Read` và trả đúng value.
  5. PUT bền đè một key đang có bản sao nóng: ô trỏ sang bản mới; `rec_live` của segment gốc giảm.
  6. Ghi dữ liệu bền gấp 10 lần RAM: không `ERR_FULL` do RAM; `check_invariants` qua suốt quá trình.
  7. Khi ô được trỏ về `home`, `span` của ô được tính lại cho bản gốc: `span_of(offset của home, total_len của bản sao − 8)`. Hai test. Bản gốc ở offset 8 096 dài 96 byte có bản sao nóng dài 104 byte: sau khi bản sao bị đẩy, ô có `span` 0 và GET phát một `Read` dài 4 096 byte. Bản gốc ở offset 4 000 dài 200 byte có bản sao nóng ở offset 64: sau khi bản sao bị đẩy, ô có `span` 1.
  8. Việc đẩy khỏi RAM gặp một bản ghi còn sống mà khoá của nó đang bị giữ thì để bản ghi lại; segment chưa được giải phóng và được xét lại ở tick sau. Test: DELETE bền đang chờ commit trên một key có bản sao nóng với `freq = 0` nằm ở đầu hàng vùng nóng; `tick` không trỏ ô về `home`; sau `SyncDone` ô bị gỡ và GET trả `NOT_FOUND`; segment được giải phóng ở tick sau đó. Đẩy khẩn trong `handle` bỏ qua segment còn bản ghi bị khoá và thử segment kế trong hàng; không giải phóng được segment nào thì lệnh nhận `ERR_FULL`.
  9. Không cấp được segment RAM cho vùng nóng thì bản ghi được xử lý như có `freq = 0`: ảnh D0 bị đẩy không tạo bản sao nóng; bản sao nóng đang bị đẩy thì ô về `home`; GET nguội không tạo bản sao nóng và vẫn trả đúng value.
  10. `check_invariants` thêm INV-9 và INV-24; INV-7 và INV-8 đọc bản ghi nguội qua `DiskView`.
- **Bất biến liên quan:** INV-7, INV-8, INV-9, INV-15, INV-18, INV-24.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-4.2.

### T-4.4 Lỗi đọc trong bộ mô phỏng

- **Mục tiêu:** Mô phỏng phủ đường đọc nguội và các lỗi của nó.
- **Đọc trước:** `sim.md` mục 3, 4, 6.7, 8, 10.
- **Nghiệm thu:**
  1. Kịch bản `cold-read`: `ram_segs = 32`, dữ liệu bền lớn hơn RAM (value phần lớn từ 2 đến 8 KiB, số bước mỗi seed đủ để RAM quay vòng ít nhất ba lần), lật bit khi đọc, đọc lỗi, đọc chậm, crash, có chế độ ép trùng tag. Lỗi đọc là thoáng qua (`sim.md` mục 4) và được tiêm ở mọi lần đọc, kể cả khi shard đang `Booting`. Việc này đổi `DEFAULT_SCENARIO` thành `cold-read` trong cùng commit (`sim.md` mục 7).
  2. `emberkv-sim --seeds 0..5000 --scenario cold-read` in `PASS 5000`.
  3. Lỗi cấy (`sim.md` mục 10): mỗi lỗi dưới đây là một file vá `crates/emberkv-sim/mutants/T-4.4-<chữ>.patch` với `# scenario: cold-read` và `# seeds: 1000`; các bất biến trong ngoặc là dòng `# expect:` của nó. `scripts/mutants.sh T-4.4` in `MUTANTS OK 5/5`. (a) GET nguội không so key (INV-2); (b) bỏ kiểm CRC của bản ghi trong lần đọc của GET nguội (INV-2, INV-3 hoặc INV-5); (c) đẩy bản sao nóng mà không trỏ ô về `home` (INV-7, INV-3 hoặc INV-6); (d) việc đẩy khỏi RAM không bỏ qua bản ghi có khoá đang bị giữ (INV-24, INV-7, INV-8, INV-3 hoặc INV-6); (e) không đọc lại sau lần đọc hỏng (INV-23, INV-3, INV-1, INV-6 hoặc INV-19).
  4. Shard không bao giờ trả `ERR_CORRUPT` trong mô phỏng, kể cả ở seed có lật bit và đọc lỗi: lần đọc lại luôn thành công, và mô hình báo INV-23 nếu gặp mã này (`sim.md` mục 6.7). Nhánh "vẫn hỏng sau khi đọc lại" được phủ bằng các test với đĩa giả dựng tay ở T-4.1 và T-4.2.
- **Bất biến liên quan:** INV-1, 2, 3, 7, 8, 9, 13, 23, 24.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-4.3.

### T-4.5 I/O file trong lớp io_uring

- **Mục tiêu:** `Read`, `Write`, `Sync`, `Trim` chạy trên file thật với `O_DIRECT`.
- **Đọc trước:** `architecture.md` mục 3 (ranh giới `unsafe`, module `emberkv_uring::sys`), 4.1 (quy ước của `Read`, `Write`, `Sync`), 16.
- **Nghiệm thu:**
  1. Ghi rồi đọc lại một vùng 1 MiB cho đúng dữ liệu.
  2. Lớp điều khiển không sắp lại thứ tự: nó nộp các lệnh theo đúng thứ tự hành động. `Sync` được nộp sau khi lõi đã nhận mọi `WriteDone` cần thiết; việc đó do lõi lo. Test: máy giả phát ba `Write`, chờ đủ ba `WriteDone` rồi phát `Sync`; khi `SyncDone` về, đọc lại file bằng `std::fs` thấy đủ dữ liệu của cả ba lần ghi.
  3. Đọc thiếu byte được trả về thành `ReadDone` mang `IoError::ShortRead`; lỗi của hệ điều hành thành `IoError::Os`. Không hoảng loạn. Ghi thiếu byte thành `WriteDone` mang lỗi, không bao giờ thành công: phần đổi kết quả của kernel thành sự kiện là một hàm riêng, và unit test của nó đưa vào các kết quả `len`, `len - 4096`, `0` và một số âm.
  4. Hệ file không hỗ trợ `O_DIRECT`: mở file trả lỗi có nêu `O_DIRECT`; có `--allow-buffered` thì mở được. Không dùng tmpfs để thử điều này, vì từ kernel 6.6 tmpfs nhận `O_DIRECT`. Phần quyết định mở lại là một hàm nhận hàm mở file làm đối số; unit test đưa vào một hàm mở giả trả `EINVAL` khi có cờ `O_DIRECT`. Nghiệm thu 1 vẫn qua với file mở không có `O_DIRECT`.
  5. 10 000 `Read` đồng thời hoàn tất đủ, đúng `io`.
  6. `Trim` dùng `ZERO_RANGE | KEEP_SIZE` (`architecture.md` mục 16). Trên hệ file hỗ trợ nó: sau `Trim` một vùng đã ghi, đọc lại thấy toàn byte 0, và số khối cấp cho file (`std::os::unix::fs::MetadataExt::blocks`) không giảm. Lỗi của `Trim` bị bỏ qua: không sự kiện nào về máy, vòng lặp chạy tiếp (thử trên tmpfs, nơi `ZERO_RANGE` không được hỗ trợ ở các kernel hiện nay; máy thử cho kết quả khác thì thử bằng một hàm `fallocate` giả trả lỗi). Sau một `Trim` lỗi, `Write` vào chính vùng đó vẫn được nộp và hoàn tất. Một `Write` chạm vùng của một `Trim` chưa hoàn tất chỉ được nộp sau khi `Trim` đó hoàn tất. Test: máy giả phát `Trim` cả một vùng 64 MiB rồi phát ngay một `Write` vào giữa vùng đó, lặp 1 000 lần ở các vị trí khác nhau; sau mỗi `WriteDone`, đọc lại luôn thấy dữ liệu vừa ghi.
  7. `emberkv_uring::sys` thêm một hàm an toàn cấp chỗ cho file (bọc `fallocate`), để `emberkv-server format` dùng. Test: tạo file 8 MiB bằng hàm này, `std::fs::metadata` trả đúng cỡ. `unsafe` và mọi lời gọi `libc` của việc này chỉ nằm trong `emberkv-uring`; `emberkv-server` vẫn có `#![forbid(unsafe_code)]`.
  8. `run` trả `Err` (máy giả phát `Fatal`) hoặc `Driver` bị huỷ trong lúc còn 64 `Read` và `Write` 1 MiB đang chạy: không bộ đệm nào được giải phóng trước khi lệnh của nó hoàn tất (`architecture.md` mục 16). Lặp 100 lần, không treo.
- **Bất biến liên quan:** không có.
- **Review:** bắt buộc (có `unsafe`).

Ghi chú cho người viết hợp đồng lúc mở chặng: `Driver::new` của chặng 2 nhận một máy đã mở sẵn. Máy có file phát `Read` ngay trong `Shard::open`, nên từ chặng này `Driver` phải nhận file và thực hiện cả các hành động mà `open` phát ra, ví dụ bằng cách nhận một hàm mở máy như `Runner` (`sim.md` mục 2). Việc thử lại khi cổng nghe còn bận (`architecture.md` mục 17) nằm ở chỗ tạo socket nghe.

### T-4.6 Server trên file và thử giết tiến trình

- **Mục tiêu:** `format` rồi `run` trên file thật; dữ liệu bền sống qua `kill -9`.
- **Đọc trước:** `architecture.md` mục 4.1 (`wall_floor`), 16, 17; `formats.md` mục 8.
- **Nghiệm thu:**
  1. `emberkv-server format --dir <thư mục> --shards 1 --shard-gb <g> --max-keys <k>` luôn tạo file `shard-000.dat` mới hoàn toàn và cấp đủ chỗ bằng hàm của `emberkv_uring::sys`, nên vùng segment toàn byte 0. File dài đúng `SEG_BASE + ssd_segs × SEG_SIZE`. Hai superblock hợp lệ: bản A có `sb_seq = 1`, bản B có `sb_seq = 2`; hai bản giống nhau ở mọi trường khác (`epoch = 0`, `clean = 0`, `ckpt_first_seg = NONE_U32`, `d0_first_seg = 0`, `ckpt_lsn = 0`). `format` không ghi gì vào vùng segment, gọi `sync_all` cho file rồi cho thư mục chứa nó trước khi báo xong, và từ chối `ssd_segs` lớn hơn `MAX_SSD_SEGS`. Ở chặng này chỉ có một shard.
  2. `format` trên thư mục đã có kho thì từ chối: thoát với mã khác 0, file cũ không đổi. Có `--force`: xoá file cũ, tạo lại và cấp chỗ lại; đọc một khối bất kỳ trong vùng segment thấy toàn byte 0.
  3. Test tích hợp: ghi key bền qua client, `kill -9` server ở thời điểm ngẫu nhiên, khởi động lại, kiểm mọi key đã được xác nhận. Lặp 200 vòng, không mất key nào.
  4. `run` khoá độc quyền file của shard bằng `std::fs::File::try_lock` và giữ khoá tới khi thoát. Test: chạy `run` thứ hai, ở cổng khác, trên cùng thư mục, rồi `format --force` trên thư mục đó: cả hai báo kho đang được dùng và thoát với mã khác 0 sau khoảng thử lại 5 giây (`architecture.md` mục 17), server thứ nhất không bị ảnh hưởng. Test thứ hai: `kill -9` server giữa lúc đang có tải ghi rồi chạy `run` ngay: server mới mở được kho mà nơi gọi không phải thử lại.
  5. `run` đọc superblock của file bằng `std::fs` trước khi sinh luồng shard, để kiểm kho và dựng `Hello`. Nó từ chối khởi động (in lý do ra stderr, thoát với mã khác 0) khi: không có superblock hợp lệ; `seg_size` khác `SEG_SIZE`; `block` khác `BLOCK`; `shard_id` không khớp tên file; `nshards` khác số file `shard-*.dat` trong thư mục; hoặc `--ram-gb` cho ít hơn `RAM_SEGS_MIN_SSD` segment RAM. `HELLO` gửi tới server đang chạy trả đúng `nshards` và `hash_seed` ghi trong superblock.
  6. `wall_floor`: lớp điều khiển đưa đồng hồ thô vào `Time`, lõi tự kẹp. Test với `Harness`: mở kho lúc `wall_s = 5 000` rồi dừng; mở lại với đồng hồ lùi về 4 000. Superblock ghi lúc mở có `wall_floor = 5 000`; PUT bền với `ttl_s = 50` nhận `expire_at = 5 050`; GET lúc đồng hồ chỉ 4 900 trả value; GET lúc đồng hồ chỉ 5 051 trả `NOT_FOUND`.
- **Bất biến liên quan:** INV-1, INV-5.
- **Review:** không cần.
- **Phụ thuộc:** T-4.5.

### T-4.7 Đo đường đọc nguội

- **Mục tiêu:** Xác nhận bằng số: một GET nguội là một lần đọc SSD.
- **Đọc trước:** `architecture.md` mục 19.
- **Nghiệm thu:**
  1. `scripts/bench.sh cold`: nạp dữ liệu bền gấp 10 lần RAM, chạy GET theo Zipf 0,99, rồi in hai tỷ số tính trên hiệu số bộ đếm của giai đoạn GET: tỷ lệ trúng RAM `hit_ram_durable / get_durable`, và số lần đọc cho mỗi GET nguội `ssd_reads_get / hit_ssd_durable`.
  2. Tỷ số thứ hai nằm trong khoảng 1,00 đến 1,01.
  3. Dòng kết quả của lệnh được dán vào báo cáo việc, kèm cấu hình máy và ghi rõ chạy trên WSL2 hay Linux trực tiếp trên máy.
- **Bất biến liên quan:** không có.
- **Review:** không cần.
- **Phụ thuộc:** T-4.6.

## Cổng chặng

- `scripts/check.sh` in `CHECK OK`.
- `scripts/sim.sh full` qua với các dòng dưới.
- sim-full: 100000 cold-read
- sim-full: 20000 durable-basic
- sim-full: 20000 cache-ram
- `scripts/mutants.sh T-4.4` in `MUTANTS OK 5/5`.
- 200 vòng `kill -9` (T-4.6 nghiệm thu 3) không mất key đã xác nhận.
- Kết quả `scripts/bench.sh cold` có trong báo cáo đóng chặng, kèm cấu hình máy.
- Review T-4.1 đến T-4.5 đạt.

## Rủi ro và điều cần người quyết

- **`kill -9` không thử được mất điện.** Nó chỉ thử crash của tiến trình; dữ liệu trong bộ đệm của kernel và của ổ vẫn còn. Mất điện thật chỉ được phủ bởi mô phỏng, cho tới khi có máy để thử.
- **WSL2.** `O_DIRECT` và `fdatasync` chạy được, nhưng đi qua đĩa ảo. Mọi con số độ trễ ở đây chỉ để tham khảo.
- **Vùng đã cấp mà chưa ghi.** Sau `fallocate` hoặc `ZERO_RANGE`, lần ghi đầu tiên vào một vùng làm hệ file phải cập nhật metadata, nên `fdatasync` của commit D0 có thể chậm hơn so với ghi đè vùng đã ghi. Ở bản đầu chấp nhận điều này; T-9.4 đo cả hai trường hợp.
- **Đọc nguội trùng key xếp hàng.** Nhiều GET cùng lúc trên một key nguội sẽ đọc SSD lần lượt. Đã ghi ở mục "Việc để sau" của `roadmap.md`; không sửa ở chặng này.
