# Chặng 6: Checkpoint, khôi phục nhanh, tắt êm

Trạng thái spec: NHÁP. Khi mở chặng, agent viết thêm "Chạm file" và "Hợp đồng" cho từng việc.

## Mục tiêu

Thời gian khôi phục không còn tỷ lệ với cả lịch sử D0: chỉ mục được chụp định kỳ xuống SSD, và khôi phục chỉ chạy lại phần D0 từ điểm chạy lại của checkpoint. Tắt êm giữ lại được phần cache đã nằm trên SSD.

## Phạm vi

- Làm: mốc cài đặt, ghi checkpoint, khởi động từ checkpoint, tắt êm, khởi động ấm, crash ở từng bước checkpoint trong mô phỏng, phép đo H8.
- Không làm: bộ dọn (tập "được trả" ở bước 3 của checkpoint luôn rỗng trong chặng này, và điều kiện kích hoạt thứ tư ở `architecture.md` mục 12.1 chưa có hiệu lực), checkpoint chỉ ghi trang đã đổi.

Các bộ đếm ghi "Từ chặng 6" trong bảng ở `architecture.md` mục 19 được thêm ở chặng này, trong việc đầu tiên dùng tới chúng.

Thay đổi cấu hình của chặng này: ba trường `ckpt_d0_bytes`, `ckpt_max_interval_s` và `ckpt_pages_per_tick` của `ShardConfig` (`architecture.md` mục 4.1) bắt đầu có hiệu lực, mặc định bằng `CKPT_D0_BYTES`, `CKPT_MAX_INTERVAL_S` và `CKPT_PAGES_PER_TICK`. Bộ mô phỏng đặt chúng rất nhỏ. Số segment một checkpoint cần (`N` ở `architecture.md` mục 7.2) từ chặng này là số thật, tính theo công thức ở mục đó.

Test cần đĩa giả đặt ở `crates/emberkv-sim/tests/` và dùng `Harness`. "Đĩa giả dựng tay" có nghĩa như ở `stage-4.md`: test ghi thẳng byte vào đĩa giả bằng `SimDisk::poke`, hoặc tự đưa một `ReadDone` mang lỗi vào máy.

## Việc

### T-6.1 Mốc cài đặt

- **Mục tiêu:** Lõi luôn biết LSN lớn nhất mà mọi lệnh bền không lớn hơn nó đã vào chỉ mục.
- **Đọc trước:** `architecture.md` mục 9.3, 12.2, 12.3 (bước 2), 13.2; `invariants.md` INV-11.
- **Nghiệm thu:**
  1. Cài đặt theo thứ tự 1, 2, 3: mốc là 3 và tập `installed` rỗng.
  2. Cài đặt theo thứ tự 2, 3, 1: mốc lần lượt là 0, 0, 3.
  3. Lệnh bền nhận `ERR_FULL` trước khi được cấp LSN không tạo lỗ hổng trong dãy LSN.
  4. Mọi LSN đã cấp đều tới được bước cài đặt, kể cả khi kết nối của nó đã đóng.
  5. Sau khôi phục, mốc bằng LSN của bản ghi được nhận cuối cùng. Không bản ghi nào được nhận: mốc bằng `ckpt_lsn` và `next_lsn = ckpt_lsn + 1`.
  6. Lõi giữ một `BTreeMap<Lsn, Addr>` các LSN đã cấp mà chưa cài đặt. Địa chỉ của phần tử nhỏ nhất là điểm chạy lại; bảng rỗng thì điểm chạy lại là đuôi D0. Test: ba lệnh bền đang chờ với LSN 5, 6, 7; cài đặt 5 và 7 thì phần tử nhỏ nhất là LSN 6 với đúng địa chỉ bản ghi của nó; cài đặt nốt 6 thì bảng rỗng.
  7. `check_invariants` kiểm thêm vế `ckpt_lsn <= install_mark <= durable_lsn < next_lsn` của INV-11.
- **Bất biến liên quan:** INV-11, INV-18.
- **Review:** không cần.

### T-6.2 Ghi checkpoint

- **Mục tiêu:** Chụp chỉ mục và bảng segment xuống dòng CKPT trong lúc lệnh vẫn chạy.
- **Đọc trước:** `architecture.md` mục 4.1 (quy ước của `Sync`), 7.2, 7.3, 12.1, 12.3, 12.4; `formats.md` mục 7.1, 8.1, 9.
- **Nghiệm thu:**
  1. Một mẫu byte cố định của từng loại mục mã hoá và giải mã đúng: loại 1 (trang chỉ mục chính, word 7 của mỗi bucket mang số ô tràn của chuỗi bucket đó), loại 2 (ô tràn của trang đó), loại 3 (khúc bảng segment), loại 4 (trạng thái, đủ mọi trường kể cả `epoch` và `replay_chain_seq`), loại 5 (kết thúc).
  2. Checkpoint được kích hoạt đúng theo ba điều kiện đầu ở `architecture.md` mục 12.1; kho chỉ có lệnh nhóm cache thì không có checkpoint định kỳ.
  3. Ô trỏ tới bản sao nóng được ghi bằng địa chỉ `home`, với `span` tính lại cho bản gốc: `span_of(offset của home, total_len của bản sao − 8)`. Ô trỏ tới bản ghi chỉ có trong RAM mà không có bản gốc được ghi là 0. Mọi ô được ghi với `freq` bằng 0. Ba quy tắc này áp cho cả mục loại 1 lẫn loại 2.
  4. Mỗi `tick` chép không quá `ckpt_pages_per_tick` trang chính. Một trang chính và toàn bộ ô tràn của nó được chép trong cùng một `tick`, bằng `export_page` (khai báo ở T-2.2). Lệnh GET và PUT vẫn được phục vụ giữa các `tick` đó.
  5. Thứ tự hành động đúng `architecture.md` mục 12.3: các `Write` của CKPT, `Sync`, `Write` superblock, `Sync`. `Sync` thứ nhất chỉ được phát khi mọi `WriteDone` của các segment CKPT đã về. Superblock mới không được nộp trước khi `SyncDone` của dữ liệu checkpoint về. `Sync` thứ hai chỉ được phát khi `WriteDone` của superblock đã về.
  6. Sau khi checkpoint có hiệu lực: segment CKPT của checkpoint trước chuyển về `Free` và có `Trim`, các dải liền nhau theo `seg_id` tăng dần gộp thành một `Trim`; checkpoint đầu tiên không trả gì. Segment CKPT đi qua `Reserved`, `Open`, `Sealed` rồi về `Free`, không qua `PendingFree`.
  7. Một mục không vắt qua hai segment; segment CKPT nối nhau qua `next_seg`, với `chain_seq` là 1, 2, 3… trong một checkpoint; mỗi segment CKPT được ghi bằng đúng một `Write` phủ `[0, min(SEG_SIZE, round_up(fill + 16, BLOCK)))` từ một ảnh đã xoá trắng; không khối nào của CKPT bị ghi lại. Mỗi lúc chỉ có một bộ đệm dựng segment CKPT: segment kế tiếp chỉ được dựng sau khi `WriteDone` của segment trước đã về.
  8. Không cấp được segment CKPT: checkpoint bị huỷ, `ckpt_aborted` tăng 1, các segment CKPT đã lấy cho nó về `Free` (có `Trim`), kho chạy tiếp với checkpoint cũ và superblock không đổi. Khi có lại segment rỗi, một checkpoint sau đó chạy trọn và có hiệu lực.
  9. Mục trạng thái: `ckpt_lsn` bằng mốc cài đặt lúc bắt đầu; `replay_seg` và `replay_off` trỏ đúng bản ghi có LSN bằng `ckpt_lsn + 1`, hoặc đuôi D0 nếu chưa có bản ghi đó; `replay_chain_seq` bằng `chain_seq` của segment `replay_seg`; `epoch` bằng epoch của lần chạy; `n_main_pages = ceil(nbuckets / 64)`; `n_overflow_slots` và `n_seg_entries` khớp số ô tràn và số mục bảng segment đã ghi.
  10. Thứ tự mục: với mỗi trang chính theo số tăng dần, mục loại 1 rồi các mục loại 2 của nó; sau đó các khúc bảng segment, một mục trạng thái, một mục kết thúc. Trang không có ô tràn thì không có mục loại 2. Trang có hơn `CKPT_OVF_SLOTS_MAX` ô tràn thì có nhiều mục loại 2 liên tiếp. Bảng segment có hơn `CKPT_SEGTAB_MAX` mục thì có nhiều mục loại 3, `id` là 0, 1, 2… Ở trang cuối của bảng chính, phần bucket còn thiếu được ghi bằng byte 0.
  11. Bảng segment trong checkpoint chỉ ghi segment SSD khác `Free`, và không ghi: segment CKPT của chính checkpoint này, segment CKPT của checkpoint trước, segment trong tập được trả.
  12. Số segment một checkpoint cần tính đúng công thức `N` ở `architecture.md` mục 7.2. Ví dụ: `n_main_pages = 16`, `n_overflow_slots = 0`, `n_segs_in_use = 10` cho `N = 2` và `RESERVE_CKPT = 6`. Segment CKPT được cấp với `reserve_at_alloc = 0` (INV-16).
- **Bất biến liên quan:** INV-10, INV-16, INV-19.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-6.1.

### T-6.3 Khởi động từ checkpoint

- **Mục tiêu:** Mở kho bằng cách nạp checkpoint rồi chạy lại phần D0 từ điểm chạy lại.
- **Đọc trước:** `architecture.md` mục 13.1, 13.2, 13.5, 18; `formats.md` mục 7.5, 7.6, 9.
- **Nghiệm thu:**
  1. Kho có checkpoint: `recover_replayed` đúng bằng số bản ghi được nhận có LSN lớn hơn `ckpt_lsn`.
  2. Kho không có checkpoint vẫn mở được như ở chặng 3.
  3. Sau khôi phục, mọi ô nhóm cache đã bị gỡ, mọi segment dòng C là `Free` và có `Trim` (dải liền nhau gộp thành một `Trim`).
  4. Bản ghi sau điểm chạy lại ghi đè một key có ô trong checkpoint: sau khôi phục chỉ còn một ô, trỏ tới bản mới.
  5. Bản ghi sau điểm chạy lại mà ô trong checkpoint đã trỏ đúng tới nó (do checkpoint mờ): không đổi gì, không tạo ô thứ hai.
  6. Bản ghi xoá sau điểm chạy lại gỡ đúng ô đã nạp từ checkpoint.
  7. Mọi lần đọc segment CKPT theo quy tắc đọc lại một lần. Checkpoint vẫn không hợp lệ sau khi đã đọc lại thì `Fatal`: `crc` của một mục sai, thiếu mục kết thúc, số lượng không khớp mục trạng thái, hoặc phần đầu của một segment trong chuỗi không hợp lệ (sai `stream`, `seg_id`, `store_id` hay thứ tự `chain_seq`).
  8. Bảng segment sau khi mở khớp `architecture.md` mục 13.5. Test dựng từng tình huống: (a) segment D0 nằm trước segment chạy lại lấy trạng thái từ bảng của checkpoint; (b) các segment D0 từ segment chạy lại trở đi được dựng lại từ chuỗi tìm thấy khi chạy lại, và mục của chúng trong bảng bị bỏ qua; (c) `next_seg` của segment chứa đuôi là `Reserved` cho D0, dù bảng ghi nó ở trạng thái khác; (d) segment CKPT của checkpoint trước còn sót trên đĩa là `Free`; (e) mọi segment không thuộc nhóm nào ở mục 13.5 là `Free` và có `Trim`, dải liền nhau gộp thành một `Trim`.
  9. Sau khôi phục rồi chạy tiếp rồi crash lần nữa trước checkpoint kế tiếp: mọi dữ liệu của cả hai lần chạy đều còn.
  10. Bản ghi sau điểm chạy lại chỉ được nhận theo `formats.md` mục 7.6, với LSN mong đợi ban đầu là `ckpt_lsn + 1` và mốc `epoch` ban đầu là `epoch` trong mục trạng thái của checkpoint. Test (đĩa giả dựng tay): tại điểm chạy lại có một bản ghi hợp lệ về CRC, đúng LSN, nhưng `epoch` nhỏ hơn `epoch` trong mục trạng thái; nó không được nhận và không được áp dụng.
  11. Điểm chạy lại trỏ vào một segment D0 chưa có phần đầu hợp lệ trên đĩa (lần commit chứa khối 0 của nó mất khi crash): chuỗi rỗng, không `Fatal`; đuôi D0 là điểm chạy lại; segment được mở mới với `chain_seq` bằng `replay_chain_seq`, và phần đầu của nó xuống đĩa cùng commit đầu tiên.
  12. Nạp checkpoint dựng lại vùng tràn bằng `import_page` (khai báo ở T-2.2): bucket chính lấy từ mục loại 1 với word 7 đặt lại bằng 0; các ô tràn của mục loại 2 được chèn lại vào bucket tràn mới cấp, nối vào đúng chuỗi theo số đếm ở word 7; ô bằng 0 trong dãy tràn bị bỏ qua. Sau khi nạp, vùng tràn không có bucket rỗi nào dở dang, và `candidates` của mọi key cho đúng các ô đã chụp.
  13. Checkpoint chụp trong lúc chuỗi bucket thay đổi vẫn nạp đúng. Test với `ckpt_pages_per_tick = 1`: bucket chính B có chuỗi B, O0, O1, và key bền K nằm ở O1; sau khi trang của B đã được chép, ô duy nhất của O0 bị gỡ và O0 được cấp cho chuỗi của một bucket thuộc trang chưa chép; checkpoint có hiệu lực, crash, mở lại: GET K trả đúng value và `check_invariants` qua.
  14. Khi nạp bảng segment: `flushed = durable = fill`. Segment D0 nằm trước segment chạy lại (và, từ chặng 7, mọi segment D1, D2) có `last_lsn = ckpt_lsn` và `first_lsn = 0`. Segment D0 từ segment chạy lại trở đi lấy `first_lsn`, `last_lsn`, `fill` từ lần duyệt khi chạy lại.
  15. Khi đọc chuỗi CKPT: số byte còn lại của segment nhỏ hơn 16, hoặc 16 byte kế tiếp đều bằng 0, thì sang segment kế trong chuỗi.
  16. `next_seg_seq` sau khôi phục là giá trị lớn nhất giữa `next_seg_seq` trong mục trạng thái và `seg_seq` lớn nhất gặp trong mọi phần đầu segment đã đọc cộng 1.
  17. Phần của segment chạy lại nằm trước điểm chạy lại được kiểm trước khi bộ đệm được giữ làm ảnh (`architecture.md` mục 13.2 bước 5). Test: segment chạy lại cũng là segment chứa đuôi; lần đọc đầu tiên của nó bị lật một bit trong value của một bản ghi nằm trước điểm chạy lại mà ô trong checkpoint còn trỏ tới. Segment được đọc lại đúng một lần (`read_retries` bằng 1), GET key đó trả đúng value, và `check_invariants` qua. Test thứ hai: ở đó có một vết rách thật còn sót của lần crash trước; kho mở được, không `Fatal`, `err_corrupt` không tăng. Test thứ ba (đĩa giả dựng tay): bản ghi ấy hỏng thật trên đĩa; GET key đó trả `ERR_CORRUPT`, PUT đè nó trả `OK` và GET sau đó trả value mới.
- **Bất biến liên quan:** INV-1, INV-4, INV-6, INV-7, INV-8, INV-11, INV-19.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-6.2.

### T-6.4 Tắt êm và khởi động ấm

- **Mục tiêu:** `Shutdown` kết thúc bằng một checkpoint dùng được cả cho nhóm cache; lần mở sau không chạy lại gì.
- **Đọc trước:** `architecture.md` mục 4.2, 13.3, 13.4, 13.5; `formats.md` mục 7.6; `protocol.md` mục 3 (`ERR_SHUTTING_DOWN`).
- **Nghiệm thu:**
  1. Sau `Shutdown`: request mới nhận `ERR_SHUTTING_DOWN`; mọi thao tác đang chờ có trả lời trước `Stopped`.
  2. Trước checkpoint cuối, mọi bộ đệm đang mở của dòng C đã được ghi xuống và mọi `WriteDone` của chúng đã về. Từ bước 3 của `architecture.md` mục 13.3 trở đi, việc đẩy khỏi RAM không nhận thêm bản ghi nào xuống dòng C.
  3. Superblock cuối có `clean = 1`; mục trạng thái có `has_cache = 1`.
  4. Mở lại: không có bản ghi D0 nào được chạy lại (`recover_replayed = 0`); key cache đã nằm trên SSD lúc tắt thì GET trả đúng value; key cache chỉ nằm trong RAM lúc tắt thì `NOT_FOUND`.
  5. Trên đường khởi động ấm, superblock với `clean = 0` và `epoch` tăng 1 được ghi và fsync trước khi shard trả lời bất kỳ request nào bằng mã khác `ERR_NOT_READY`.
  6. Tắt êm, mở lại, rồi crash ngay: lần mở sau đó đi đường khôi phục sau crash, và mọi key cache là `NOT_FOUND`.
  7. Crash giữa lúc tắt êm (trước superblock cuối): lần mở sau đi đường khôi phục sau crash, không mất key bền nào đã xác nhận.
  8. `emberkv-server` nhận `SIGTERM` thì tắt êm và thoát với mã 0; test tích hợp kiểm key cache sống qua một lần khởi động lại.
  9. Khởi động ấm vẫn đọc segment D0 tại điểm chạy lại để dựng ảnh của segment đang mở. Nếu ở đó có một bản ghi được nhận theo `formats.md` mục 7.6 thì superblock này không phải bản mới nhất: shard bỏ đường ấm và đi đường khôi phục sau crash. Test (đĩa giả dựng tay): tắt êm, mở lại, ghi thêm lệnh bền được xác nhận, dừng đột ngột, rồi làm hỏng bản superblock mới nhất để kho lùi về bản có `clean = 1`; lần mở sau phải đi đường khôi phục, và mọi lệnh bền đã xác nhận của lần chạy thứ hai còn đủ.
  10. Sau khởi động ấm, bảng segment khớp `architecture.md` mục 13.5: mục dòng C được giữ nguyên, riêng segment dòng C đang `Open` lúc tắt thành `Sealed`. Bản ghi cache được nhận sau đó vào một segment mới.
  11. `Shutdown` tới khi shard đang `Booting`: được ghi nhớ, và shard chuyển sang `Draining` ngay khi tới `Ready`. `Shutdown` tới khi một checkpoint định kỳ đang chạy: checkpoint đó chạy xong rồi checkpoint tắt êm mới chạy.
  12. Khởi động ấm kiểm phần ảnh nằm trước điểm chạy lại như ở T-6.3 nghiệm thu 17. Test: lật một bit ở lần đọc đầu tiên của segment D0 đó; segment được đọc lại đúng một lần và GET trả đúng value.
- **Bất biến liên quan:** INV-4, INV-10, INV-19, INV-20.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-6.3.

### T-6.5 Kịch bản mô phỏng

- **Mục tiêu:** Crash ở mọi bước của checkpoint và của tắt êm, trên một chỉ mục đủ lớn để checkpoint thật sự chép rải qua nhiều `tick`.
- **Đọc trước:** `sim.md` mục 3, 4, 6.2, 6.3, 6.4, 6.7, 8, 10; `architecture.md` mục 12.3.
- **Nghiệm thu:**
  1. Kịch bản `ckpt`: `ram_segs = 32`, RAM nhỏ hơn dữ liệu; chỉ mục từ 16 trang trở lên (`nbuckets` từ 1024), tập key đủ lớn để nhiều bucket có chuỗi tràn; `ckpt_pages_per_tick = 1`; checkpoint sau mỗi vài chục KiB của D0; có đọc chậm, để có lệnh đã bền mà chưa cài đặt; có lật bit khi đọc và đọc lỗi, kể cả lúc `Booting`; dòng cache trên SSD bật với hạn còn lại từ 600 giây; workload có DELETE và PUT lại trên nhóm cache, để bucket tràn bị gỡ và dùng lại trong lúc checkpoint chạy; crash nhắm vào từng bước của `architecture.md` mục 12.3 (giữa các `Write` của CKPT, trước và sau từng `Sync`, giữa lúc ghi superblock); tắt êm rồi mở lại; crash ngay sau khởi động ấm. Việc này đổi `DEFAULT_SCENARIO` thành `ckpt` trong cùng commit (`sim.md` mục 7).
  2. `emberkv-sim --seeds 0..5000 --scenario ckpt` in `PASS 5000`.
  3. Lỗi cấy (`sim.md` mục 10): mỗi lỗi dưới đây là một file vá `crates/emberkv-sim/mutants/T-6.5-<chữ>.patch` với `# scenario: ckpt` và `# seeds: 1000`; các bất biến trong ngoặc là dòng `# expect:` của nó. `scripts/mutants.sh T-6.5` in `MUTANTS OK 7/7`. (a) ghi superblock trước khi dữ liệu checkpoint được fsync (INV-19); (b) lấy `ckpt_lsn` bằng `durable_lsn` thay vì mốc cài đặt (INV-1 hoặc INV-11); (c) khởi động ấm không ghi `clean = 0` trước khi nhận request (INV-20 hoặc INV-4); (d) trả segment CKPT cũ trước khi superblock mới bền (INV-19); (e) ghi ô của bản sao nóng bằng địa chỉ RAM thay vì `home` (INV-7 hoặc INV-1); (f) khôi phục không gỡ ô nhóm cache khi `clean = 0` (INV-7 hoặc INV-4); (g) chép trang chính và ô tràn của nó ở hai `tick` khác nhau (INV-1, INV-7, INV-8 hoặc INV-19).
  4. `check_invariants` thêm INV-20. Ở mỗi lần mở lại (sau crash hoặc sau tắt êm) `Runner` vẫn làm hai điều đã có từ chặng 1, và kịch bản `ckpt` phải đi qua cả hai. Một: gọi `check_invariants` ngay khi shard sang `Ready`, trước khi GET mọi key. Hai: nếu shard phát `Fatal` trong lúc mở lại thì dòng `FAIL` mang `inv=INV-19` thay cho `inv=FATAL`, vì kho phải mở lại được từ những gì đã bền (`sim.md` mục 6.4 và mục 7). Phép kiểm superblock của INV-19 trên đĩa giả (`sim.md` mục 3) có từ chặng 3 và vẫn chạy.
- **Bất biến liên quan:** INV-1, 4, 6, 7, 8, 10, 11, 13, 19, 20.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-6.4.

### T-6.6 Đo H8

- **Mục tiêu:** Thời gian từ lúc khởi động tới `Ready` sau một lần `kill -9`.
- **Đọc trước:** `design.md` mục 6; `architecture.md` mục 19.
- **Nghiệm thu:**
  1. `scripts/bench.sh h8`: nạp dữ liệu bền với value 1 KiB; chạy tải 50% đọc, 50% ghi đè, Zipf 0,99, vòng kín 64 kết nối; `kill -9` ở thời điểm ngẫu nhiên; khởi động lại; đo thời gian từ lúc khởi động tới khi `HELLO` được trả lời rồi một GET nhận trả lời khác `ERR_NOT_READY`. Lặp 10 lần, in trung vị và giá trị lớn nhất. H8 so trung vị với ngưỡng 10 giây.
  2. Chạy ở 80 GB trên Linux trực tiếp trên máy nếu có đủ chỗ. Nếu không: chạy ở ba cỡ 5, 10 và 20 GB, báo cáo cả ba, và ghi H8 là `CHƯA KẾT LUẬN`.
  3. Báo cáo tách thời gian thành ba phần: nạp checkpoint, chạy lại D0, phần còn lại. Kèm `recover_replayed` và `recover_verify_reads` của từng lần khôi phục, và tỷ số `ssd_bytes_ckpt / ssd_bytes_d0` của giai đoạn chạy tải.
  4. 200 vòng `kill -9` của chặng 4 (T-4.6 nghiệm thu 3) chạy lại với checkpoint bật: không mất key đã xác nhận.
- **Bất biến liên quan:** INV-1.
- **Review:** không cần.
- **Phụ thuộc:** T-6.5.

## Cổng chặng

- `scripts/check.sh` in `CHECK OK`.
- `scripts/sim.sh full` qua với các dòng dưới.
- sim-full: 100000 ckpt
- sim-full: 20000 cache-ssd
- sim-full: 20000 cold-read
- sim-full: 20000 durable-basic
- sim-full: 20000 cache-ram
- `scripts/mutants.sh T-6.5` in `MUTANTS OK 7/7`.
- Phép đo H8 đã chạy và có trong báo cáo đóng chặng (ngưỡng: trung vị không quá 10 giây với 80 GB).
- Review T-6.2, T-6.3, T-6.4, T-6.5 đạt.

## Rủi ro và điều cần người quyết

- **H8 `TRƯỢT` vì chạy lại D0.** Mỗi bản ghi chạy lại mà ghi đè một key nguội tốn một lần đọc xác minh. Với tải ghi đè nặng, phần này lấn át thời gian nạp checkpoint. Núm chỉnh đầu tiên là `ckpt_d0_bytes`; đổi mặc định cần `D-n`. H8 `TRƯỢT` hay `CHƯA KẾT LUẬN` không chặn việc đóng chặng; người ghi quyết định vào báo cáo đóng chặng, và không đổi ngưỡng sau khi đã thấy số.
- **Lượng ghi của checkpoint.** Mỗi checkpoint ghi lại toàn bộ chỉ mục (D-12). Tỷ số `ssd_bytes_ckpt / ssd_bytes_d0` đo ở T-6.6 nghiệm thu 3 được nêu trong báo cáo đóng chặng; con số này đi vào H4 ở chặng 7.
- **Không có đường lùi về checkpoint cũ.** Checkpoint mới nhất hỏng thì kho không mở được. Đã chấp nhận ở bản đầu; nếu muốn đổi thì mở `D-n`.
