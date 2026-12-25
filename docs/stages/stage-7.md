# Chặng 7: Bộ dọn nhóm bền

Trạng thái spec: NHÁP. Khi mở chặng, agent viết thêm "Chạm file" và "Hợp đồng" cho từng việc.

## Mục tiêu

Chỗ của bản ghi bền đã bị ghi đè hoặc xoá được thu hồi. Bản ghi còn sống được chép sang dòng nguội hơn, segment cũ được trả sau checkpoint kế tiếp. Kho chạy được vô hạn với SSD đầy 75%.

## Phạm vi

- Làm: đường ghi của D1 và D2, chọn segment, thủ tục dọn, cách ly segment có bản ghi hỏng, trả segment sau checkpoint, điều kiện kích hoạt checkpoint thứ tư, kịch bản `cleaner` và `all`, phép đo H4, chạy thử 24 giờ.
- Không làm: nhiều shard, dọn chạy song song với checkpoint.

Các bộ đếm ghi "Từ chặng 7" trong bảng ở `architecture.md` mục 19 được thêm ở chặng này, trong việc đầu tiên dùng tới chúng.

Test cần đĩa giả đặt ở `crates/emberkv-sim/tests/` và dùng `Harness`. "Đĩa giả dựng tay" có nghĩa như ở `stage-4.md`: test ghi thẳng byte vào đĩa giả bằng `SimDisk::poke`, hoặc tự đưa một `ReadDone` mang lỗi vào máy.

## Việc

### T-7.1 Dòng D1 và D2

- **Mục tiêu:** Hai dòng ghi mới cho bản ghi bền được chép bởi bộ dọn.
- **Đọc trước:** `architecture.md` mục 7, 12.3 (bước 1), 13.5, 14.3 (đoạn cuối); `formats.md` mục 7.
- **Nghiệm thu:**
  1. Mỗi dòng có tối đa một segment đang mở; mỗi lần ghi bắt đầu ở một khối mới; không khối nào bị ghi lại.
  2. Bản ghi được chép giữ nguyên `lsn`, `expire_at`, `flags` và `epoch` gốc; `walk_segment` đọc lại đúng.
  3. Bước 1 của checkpoint chờ cho tới khi mọi byte đã nối vào D1 và D2 được ghi và fsync. `Sync` của bước này chỉ được phát khi mọi `WriteDone` của D1 và D2 đã về.
  4. Bản ghi vừa nối vào D1 đọc được từ ảnh trong RAM trước khi `WriteDone` về.
  5. D1 và D2 chỉ được cấp segment khi số segment rỗi lớn hơn `RESERVE_CKPT` (bảng ở `architecture.md` mục 7.2). Ở mức không lớn hơn `RESERVE_CLEAN`, D1 và D2 vẫn được cấp trong khi D0 và dòng C thì không. Segment D1, D2 được cấp với `reserve_at_alloc = RESERVE_CKPT` (INV-16).
  6. Sau khôi phục, segment D1, D2 đang `Open` trong bảng segment của checkpoint thành `Sealed` (`architecture.md` mục 13.5); bản chép kế tiếp vào một segment mới.
- **Bất biến liên quan:** INV-10, INV-16.
- **Review:** không cần.

### T-7.2 Chọn segment

- **Mục tiêu:** Chọn đúng segment đáng dọn nhất, và không bao giờ chọn segment chưa được phép.
- **Đọc trước:** `architecture.md` mục 7.2, 7.4, 14.1, 14.2.
- **Nghiệm thu:**
  1. Segment có `last_lsn` lớn hơn `ckpt_lsn` của checkpoint bền gần nhất không bao giờ là ứng viên.
  2. Segment đang `Open`, `Reserved`, `PendingFree`, hoặc thuộc dòng C, CKPT không bao giờ là ứng viên. Segment có `bad = true` cũng vậy.
  3. Với các bộ (`rec_live`, `rec_total`, tuổi) cho trước trong test, segment được chọn đúng theo công thức điểm; bằng điểm thì `seg_id` nhỏ hơn thắng.
  4. Segment không còn bản ghi sống (`u = 0`) có điểm cao nhất. Segment có `u = 1` (điểm 0) không bao giờ được chọn.
  5. Bộ dọn chỉ bắt đầu một segment khi một trong hai điều kiện ở `architecture.md` mục 14.1 đúng và không có checkpoint đang chạy. Test từng trường hợp: số rỗi không lớn hơn `LOW_WATER` nhưng cộng thêm số `PendingFree` thì lớn hơn, và không có segment cache nào: không bắt đầu; số rỗi cộng `PendingFree` không lớn hơn `LOW_WATER`: bắt đầu; số rỗi trong khoảng tới `LOW_WATER + LOW_WATER_SLACK`, có segment cache đã đóng, rác nhóm bền trên `DURABLE_GARBAGE_PCT`: bắt đầu; cũng vậy nhưng rác không vượt mức đó: không bắt đầu.
  6. Hai tổng `rec_total` và `rec_live` của nhóm bền mà `SegTab` giữ sẵn luôn bằng tổng tính lại bằng cách quét bảng segment (unit test qua một chuỗi thao tác ngẫu nhiên, và một lần nữa sau khi mở lại kho).
  7. Bộ dọn không bắt đầu dọn một segment khi chỗ còn lại ở đích (segment đang mở của dòng đích cộng số segment mà D1, D2 còn được cấp theo `architecture.md` mục 7.2) nhỏ hơn lượng sống ước tính của nó.
- **Bất biến liên quan:** INV-12.
- **Review:** không cần.
- **Phụ thuộc:** T-7.1.

### T-7.3 Dọn một segment

- **Mục tiêu:** Chép bản ghi sống đi, sửa ô, đưa segment sang `PendingFree`.
- **Đọc trước:** `architecture.md` mục 6.3, 7.4, 8.4, 14.3, 15, 18; `invariants.md` INV-9, INV-12, INV-18, INV-24.
- **Nghiệm thu:**
  1. Bản ghi có ô trỏ đúng địa chỉ của nó được chép; ô trỏ sang địa chỉ mới, với `span` tính cho vị trí mới; GET trả đúng value.
  2. Bản ghi có bản sao nóng: bản gốc được chép, trường `home` của bản sao nóng trong RAM được sửa và `crc` của nó vẫn đúng; ô vẫn trỏ tới bản sao nóng. Khi bản sao nóng đó bị đẩy sau này, ô trỏ về `home` mới với `span` tính lại cho bản chép: `span_of(offset của home, total_len của bản sao − 8)`.
  3. Bản ghi đã bị ghi đè, bản ghi xoá, bản ghi hết hạn: không được chép.
  4. Lệnh PUT hoặc DELETE bền tới giữa lúc dọn, trên một key có bản ghi trong segment đang dọn: lệnh giữ khoá, nên bộ dọn bỏ qua bản ghi đó và quay lại sau khi khoá nhả. Kết quả cuối đúng theo thứ tự tới; key có tối đa một ô; không ô nào trỏ vào bản đã bị thay.
  5. Lệnh đang giữ khoá theo key (PUT hoặc DELETE bền đang chờ đọc xác minh, GET nguội đang chờ `Read`) khi bộ dọn tới bản ghi của key đó: bộ dọn bỏ qua bản ghi, không chép và không đổi ô; lệnh hoàn tất đúng; sau khi khoá nhả bộ dọn quay lại và xử lý bản ghi theo trạng thái lúc đó. Segment chỉ sang `PendingFree` sau khi mọi bản ghi bị bỏ qua đã được xử lý.
  6. Việc dọn tôn trọng `TICK_BUDGET` và ghi nhớ vị trí giữa các `tick`.
  7. Bộ dọn đặt về 0 phần bộ đệm từ `fill` trở đi, rồi duyệt khoan dung (`architecture.md` mục 7.4): gặp bản ghi không hợp lệ thì nhảy tới đầu khối kế tiếp và duyệt tiếp tới hết segment. `total_len = 0` mà phần còn lại của khối khác 0 cũng là vùng không hợp lệ; `walk_segment` không báo chỗ này nên bộ dọn phải tự kiểm. Test: lần đọc của bộ dọn trả về một segment có `total_len` của một bản ghi còn sống dài 2 048 byte bị lật thành 0, và khối kế tiếp bắt đầu bằng một bản ghi hợp lệ (test tự đưa `ReadDone`); segment được đọc lại, bản ghi đó được chép, và GET trả đúng value. Test: một segment D0 có vết rách của một lô bị mất ở giữa được dọn hết, sang `PendingFree`, không bị cách ly, và mọi bản ghi sống của nó được chép. Khi lượt duyệt đã gặp vùng không hợp lệ, bộ dọn quét chỉ mục và các bản sao nóng tìm ô và `home` còn trỏ vào segment; còn tham chiếu thì cứu bản ghi theo đúng địa chỉ trong ô. Chỉ khi một tham chiếu trỏ tới bản ghi không hợp lệ sau khi đã đọc lại segment một lần (đĩa giả dựng tay) thì segment mới bị cách ly: nó giữ trạng thái `Sealed` với `bad = true`, không bao giờ được chọn dọn nữa, các ô còn trỏ vào nó giữ nguyên, `clean_quarantined` tăng 1. `ReadDone` mang lỗi sau khi đã đọc lại: không dọn segment ở lượt này, `err_read` tăng 1.
  8. Đích của bản chép theo đúng thang D0 sang D1, D1 sang D2, D2 ở lại D2.
  9. Thứ tự việc nền trong một `tick` đúng `architecture.md` mục 15. Test dựng một `tick` có việc cho bơm commit, đẩy khỏi RAM, thu hồi segment cache và một bước dọn, rồi so thứ tự các hành động trong `Harness::action_log` với thứ tự ở mục đó. Test thứ hai thay bước dọn bằng một bước checkpoint.
- **Bất biến liên quan:** INV-7, INV-8, INV-9, INV-12, INV-18, INV-24.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-7.2.

Ghi chú cho người viết hợp đồng lúc mở chặng: ảnh của segment `RAM_HOT` phải sửa được tại chỗ để cập nhật `home`. Chỗ này cần đọc lại `architecture.md` mục 7.1 về `SegImage`.

### T-7.4 Trả segment và checkpoint vì thiếu chỗ

- **Mục tiêu:** Segment đã dọn chỉ được dùng lại khi an toàn, và được trả kịp trước khi lệnh bền bị từ chối.
- **Đọc trước:** `architecture.md` mục 7.2, 7.3, 12.1, 12.3 (bước 3 và 8), 12.4, 14.1.
- **Nghiệm thu:**
  1. Segment `PendingFree` không được cấp lại trước khi một checkpoint bắt đầu sau lúc nó vào trạng thái đó trở nên bền.
  2. Segment vào `PendingFree` trong lúc một checkpoint đang chạy không nằm trong tập được trả của checkpoint ấy. (Bộ dọn nghỉ trong lúc checkpoint, nên test dựng tình huống này bằng tay.)
  3. Sau khi checkpoint có hiệu lực, tập được trả chuyển về `Free` và có `Trim`. Các dải liền nhau theo `seg_id` tăng dần, kể cả segment CKPT của checkpoint trước, gộp thành một `Trim`.
  4. Điều kiện kích hoạt checkpoint thứ tư (`architecture.md` mục 12.1). Test dựng riêng từng dòng a, b, c, d của bảng ở mục đó, mỗi dòng hai lần: đúng ngưỡng thì một checkpoint được kích hoạt ngay, dù chưa tới ngưỡng D0; kém ngưỡng một segment, và các dòng khác đều sai, thì không. Dòng d có hai test: một với `PendingFree`, một với segment chưa đủ điều kiện dọn chỉ vì `last_lsn` lớn hơn `ckpt_lsn`.
  5. PUT bền tới khi số segment rỗi không lớn hơn `RESERVE_PUT`: nhận `ERR_FULL` ngay, không bản ghi nào được nối và không LSN nào được cấp; `full_ssd` tăng 1. Sau khi bộ dọn và checkpoint đưa số rỗi lên trên `RESERVE_PUT`, PUT bền kế tiếp thành công.
  6. Kho đầy dữ liệu bền còn sống thật sự (không còn gì để dọn): PUT bền nhận `ERR_FULL` lặp lại; GET vẫn chạy; DELETE bền vẫn được nhận theo ngưỡng ở nghiệm thu 7. DELETE một nửa số key, chạy tới khi rảnh để bộ dọn và checkpoint chạy, rồi PUT bền lại thành công.
  7. DELETE bền khi kho đầy: lệnh tới khi số rỗi lớn hơn `RESERVE_DELETE` ghi được bản ghi xoá và trả `OK`, kể cả khi PUT bền đang nhận `ERR_FULL`. Lệnh tới khi số rỗi không lớn hơn `RESERVE_DELETE` nhận `ERR_FULL`.
  8. Bảng mức dự trữ ở `architecture.md` mục 7.2 đúng ở cả bốn tầng. Test đặt số segment rỗi lần lượt ở từng mức: không lớn hơn `RESERVE_CKPT` thì chỉ dòng CKPT được cấp; không lớn hơn `RESERVE_CLEAN` thì thêm D1, D2; không lớn hơn `RESERVE_DELETE` thì thêm D0, và DELETE bền bị từ chối; không lớn hơn `RESERVE_PUT` thì PUT bền bị từ chối và dòng C không được cấp; không lớn hơn `LOW_WATER` thì mọi dòng được cấp và việc thu hồi chạy.
- **Bất biến liên quan:** INV-12, INV-16, INV-23.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-7.3.

### T-7.5 Kịch bản mô phỏng

- **Mục tiêu:** Dọn liên tục dưới crash, và một kịch bản bật mọi thứ.
- **Đọc trước:** `sim.md` mục 4, 6.4, 6.7, 8, 10; `invariants.md` INV-12, INV-18.
- **Nghiệm thu:**
  1. Kịch bản `cleaner`: 64 segment SSD, `ram_segs = 32`, chủ yếu ghi đè nhóm bền với value phần lớn từ 2 đến 8 KiB, SSD luôn gần đầy, RAM nhỏ hơn dữ liệu và có đọc chậm (để có lệnh giữ khoá trong lúc bộ dọn chạy), lật bit khi đọc và đọc lỗi, crash nhắm vào từng bước của `architecture.md` mục 14.3 và vào khoảng giữa lúc dọn xong và checkpoint kế tiếp, và ép crash ngay trước một lượt dọn để `rec_live` lệch.
  2. Kịch bản `all`: mọi lỗi và mọi tính năng cùng lúc, tham số lấy ngẫu nhiên theo seed trong các khoảng của những kịch bản trước; `ram_segs` không dưới `RAM_SEGS_MIN_SSD`. Việc này đổi `DEFAULT_SCENARIO` thành `all` trong cùng commit (`sim.md` mục 7).
  3. `emberkv-sim --seeds 0..5000 --scenario cleaner` và `emberkv-sim --seeds 0..5000 --scenario all` đều in `PASS 5000`.
  4. Lỗi cấy (`sim.md` mục 10): mỗi lỗi dưới đây là một file vá `crates/emberkv-sim/mutants/T-7.5-<chữ>.patch` với `# scenario: cleaner` và `# seeds: 2000`; các bất biến trong ngoặc là dòng `# expect:` của nó. `scripts/mutants.sh T-7.5` in `MUTANTS OK 7/7`. (a) dùng lại segment `PendingFree` ngay sau khi dọn (INV-12, INV-7 hoặc INV-1); (b) dọn segment có `last_lsn` lớn hơn `ckpt_lsn` (INV-11, INV-12, INV-1 hoặc INV-6); (c) không sửa `home` của bản sao nóng khi chép bản gốc (INV-9 hoặc INV-12); (d) bộ dọn coi bản ghi chỉ còn sống qua bản sao nóng là đã chết (INV-9, INV-12 hoặc INV-1); (e) trả segment bền dựa vào `rec_live = 0` mà không duyệt (INV-7, INV-9, INV-12 hoặc INV-1); (f) checkpoint bắt đầu khi D1 chưa fsync (INV-18, INV-7 hoặc INV-1); (g) bộ dọn chép bản ghi có khoá đang bị giữ (INV-24 hoặc INV-8).
  5. `check_invariants` thêm INV-12, và kiểm INV-18 theo đúng phát biểu một câu ở `invariants.md`: bản ghi mà ô trỏ tới, đi qua `home` nếu là bản sao nóng, phải có một bản đã fsync (`DiskView::is_stable`), cùng key và cùng `lsn`, nằm trong một segment chưa bị dùng lại.
- **Bất biến liên quan:** INV-1, 6, 7, 8, 9, 12, 13, 16, 18, 23, 24.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-7.4.

### T-7.6 Đo H4 và chạy 24 giờ

- **Mục tiêu:** Hệ số khuếch đại ghi của nhóm bền, và bằng chứng kho chạy lâu không rò.
- **Đọc trước:** `design.md` mục 6; `architecture.md` mục 19.
- **Nghiệm thu:**
  1. `scripts/bench.sh h4`: nạp nhóm bền tới 75% dung lượng SSD, rồi ghi đè lượng dữ liệu bằng 3 lần dung lượng SSD. Chạy hai tải: Zipf 0,99 và phân bố đều.
  2. In hai tỷ số, tính trên hiệu số bộ đếm của giai đoạn ghi đè: `(ssd_bytes_d0 + ssd_bytes_d1 + ssd_bytes_d2) / client_bytes_durable`; và H4 = `(ssd_bytes_d0 + ssd_bytes_d1 + ssd_bytes_d2 + ssd_bytes_ckpt) / client_bytes_durable`.
  3. Ngưỡng H4 áp cho tỷ số thứ hai với tải Zipf 0,99. Kết quả của tải đều được báo cáo kèm, không dùng để kết luận.
  4. Chạy 24 giờ tải trộn hai nhóm, dữ liệu bền còn sống chiếm 40% SSD và nhóm cache lấp phần còn lại: không `Fatal`, không `ERR_CORRUPT`; RSS ở giờ thứ 24 không quá 1,05 lần RSS ở giờ thứ 2; trong 12 giờ cuối `full_ssd` không tăng, và nhóm cache vẫn còn segment trên SSD ở mọi lần lấy mẫu. Sau đó chạy thêm 2 giờ chỉ với nhóm bền trên một kho mới, dữ liệu còn sống chiếm 75% SSD: `full_ssd` không tăng. RSS của tiến trình, `segs_free` và `segs_pending` được lấy mẫu mỗi phút, lưu vào báo cáo.
  5. Sau 24 giờ: `kill -9`, khởi động lại, kiểm một mẫu 1 triệu key bền với bản ghi của client.
- **Bất biến liên quan:** INV-1.
- **Review:** không cần.
- **Phụ thuộc:** T-7.5.

## Cổng chặng

- `scripts/check.sh` in `CHECK OK`.
- `scripts/sim.sh full` qua với các dòng dưới.
- sim-full: 200000 all
- sim-full: 100000 cleaner
- `scripts/mutants.sh T-7.5` in `MUTANTS OK 7/7`.
- Phép đo H4 đã chạy và có trong báo cáo đóng chặng (ngưỡng: không lớn hơn 2, với tải Zipf 0,99, có tính byte checkpoint).
- Chạy 24 giờ đạt T-7.6 nghiệm thu 4 và 5.
- Review T-7.3, T-7.4, T-7.5 đạt.

## Rủi ro và điều cần người quyết

- **Tải của H4.** Việc tính byte checkpoint vào H4 đã chốt ở D-12. Phần còn mở là tải: spec này đề xuất Zipf 0,99. Người quyết lúc mở chặng; nếu chọn khác thì ghi `D-n`. H4 `TRƯỢT` hay `CHƯA KẾT LUẬN` không chặn việc đóng chặng; người ghi quyết định vào báo cáo đóng chặng, và không đổi ngưỡng sau khi đã thấy số.
- **H4 có khả năng `TRƯỢT` ở mức đầy 75%.** Một mô hình đơn giản của việc cấp phát, dọn và checkpoint (bản ghi 1 KB, Zipf 0,99) cho khoảng 2,3 khi không tính checkpoint và 3,0 khi tính; ở mức đầy 60% là khoảng 1,5 và 2,1. Value lớn hơn thì phần của checkpoint nhỏ đi. Muốn đổi mức đầy hay ngưỡng thì phải mở `D-n` lúc mở chặng, trước khi đo.
- **Các hằng của việc thu hồi** (`LOW_WATER_PCT`, `CKPT_FREE_DIV`, `CKPT_YIELD_DIV`, `CKPT_URGENT_DIV`, `DURABLE_GARBAGE_PCT`) chọn từ cùng mô hình đó: PUT bền không bị từ chối khi dữ liệu còn sống tới 75% SSD, với cả Zipf 0,99 lẫn tải đều; ở 80% với tải đều thì có. T-7.6 kiểm lại trên code thật.
- **Dọn và khoá theo key.** Đây là chỗ tương tác phức tạp nhất của cả dự án (nghiệm thu 4 và 5 của T-7.3). Quy tắc đã chốt ở `architecture.md` mục 6.3: bộ dọn bỏ qua bản ghi có khoá đang bị giữ và quay lại sau (INV-24). Nếu lúc mở chặng thấy mục 14.3 chưa đủ để viết hợp đồng, dừng lại và mở `D-n` thay vì tự chọn.
- **INV-18 và bản chép chưa fsync.** Bản chép của bộ dọn được ô trỏ tới trước khi nó được fsync. Điều này an toàn vì bản gốc còn nguyên cho tới checkpoint kế tiếp. INV-18 ở `invariants.md` phát biểu bằng một câu phủ cả trường hợp này, kể cả bản chép của một bản chép (D1 sang D2) và bản sao nóng có `home` vừa được sửa; bộ kiểm phải hiện thực đúng câu đó.
- **Cổng mô phỏng đầy đủ của chặng này chạy lâu.** Seed của `cleaner` và `all` dài hơn mọi kịch bản trước, vì phải ghi vài lần dung lượng SSD giả. Ở 2,5 giây mỗi seed trên 8 lõi, 300 000 seed mất khoảng 26 giờ. Xếp nó chạy nền qua đêm, cùng lượt với phép chạy 24 giờ nếu máy đủ lõi. Muốn bớt số seed thì người quyết lúc mở chặng, không phải lúc cổng đang chạy.
- **Chạy 24 giờ trên WSL2** là đủ để tìm rò rỉ, không đủ để kết luận về hiệu năng.
