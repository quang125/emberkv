# Chặng 5: Dòng cache trên SSD

Trạng thái spec: NHÁP. Khi mở chặng, agent viết thêm "Chạm file" và "Hợp đồng" cho từng việc.

## Mục tiêu

Bản ghi cache đáng giữ thì tràn xuống SSD thay vì bị bỏ. Chỗ trên SSD được thu về bằng cách bỏ nguyên segment hết hạn, và khi thiếu chỗ thì bỏ segment cũ nhất. Đây là chặng kiểm hai giả thuyết về lượng ghi của nhóm cache.

## Phạm vi

- Làm: nhận bản ghi cache xuống tám dòng C, ghi segment, đọc nguội cho nhóm cache, hết hạn nguyên segment, đẩy có giữ lại, mức dự trữ áp cho dòng C, công cụ phát lại trace, hai cờ chỉ để đo (`--wall-scale`, `--speed`).
- Không làm: checkpoint (nên nhóm cache vẫn mất hết khi khởi động lại, kể cả tắt êm), bộ dọn nhóm bền.

Các bộ đếm ghi "Từ chặng 5" trong bảng ở `architecture.md` mục 19 được thêm ở chặng này, trong việc đầu tiên dùng tới chúng.

Test cần đĩa giả đặt ở `crates/emberkv-sim/tests/` và dùng `Harness`. "Đĩa giả dựng tay" có nghĩa như ở `stage-4.md`: test ghi thẳng byte vào đĩa giả bằng `SimDisk::poke`, hoặc tự đưa một `ReadDone` mang lỗi vào máy.

## Việc

### T-5.1 Nhận bản ghi cache xuống SSD

- **Mục tiêu:** Việc đẩy khỏi RAM đưa bản ghi đủ điều kiện vào đúng dòng C.
- **Đọc trước:** `architecture.md` mục 7.2, 8.1, 8.3, 8.4 (các dòng "kho có SSD"), 11.1; `formats.md` mục 7.2, 7.3.
- **Nghiệm thu:**
  1. Bản ghi cache có `freq = 1`, hạn còn lại 3 600 giây, rời vùng mới: nằm trong bộ đệm của dòng C1; ô trỏ địa chỉ mới; `freq` bằng 0; `ram_to_ssd` tăng 1.
  2. Bản ghi cache có `freq = 1` rời vùng mới với hạn còn lại 599 giây: không được nhận, ô bị gỡ, `ram_drop_short_ttl` tăng 1. Không có hạn: vào C7.
  3. Bản ghi cache có `freq = 0` rời vùng mới: không được nhận, dù hạn còn dài; `ram_drop_cold` tăng 1.
  4. Bản ghi vừa nhận, chưa ghi xuống SSD, vẫn GET được từ bộ đệm mà không phát `Read`.
  5. Dòng C chỉ được cấp segment khi số segment rỗi lớn hơn `RESERVE_PUT`. Không cấp được: bản ghi đang được nhận bị bỏ (ô bị gỡ, băm ghi vào bộ lọc "vừa bị bỏ"), `ram_drop_no_space` tăng 1, lệnh đang chạy không bị chặn.
  6. `max_expire` của segment bằng hạn xa nhất của các bản ghi trong nó; segment của C7 có `max_expire = 0`.
  7. Bản ghi cache có `freq = 0` rời vùng nóng với hạn còn lại từ `MIN_SSD_TTL`, hoặc không có hạn: được nhận xuống dòng C theo lớp TTL. Hạn còn lại ngắn hơn: ô bị gỡ.
- **Bất biến liên quan:** INV-3, INV-7, INV-8.
- **Review:** bắt buộc.

### T-5.2 Ghi segment cache

- **Mục tiêu:** Bộ đệm đầy thì thành một lần ghi 1 MiB, không fsync; bản ghi cache trên SSD đọc lại được.
- **Đọc trước:** `architecture.md` mục 6.2, 7.1, 8.1, 9.1 (bước 4 đến 9), 9.2, 9.4, 11.1 (bước 4), 18.
- **Nghiệm thu:**
  1. Bộ đệm đầy phát đúng một `Write` dài 1 MiB và không có `Sync` nào. `ssd_bytes_c` tăng đúng `SEG_SIZE`.
  2. Ảnh ở lại RAM tới khi `WriteDone` về, rồi bị bỏ; sau đó GET bản ghi trong segment ấy phát một `Read`, và `hit_ssd_cache` tăng 1.
  3. Mỗi dòng C có tối đa một segment đang mở; dòng không có bản ghi nào thì không giữ bộ đệm.
  4. Segment vừa ghi đọc lại được bằng `walk_segment`, phần đầu hợp lệ, `stream` đúng.
  5. Bản ghi cache nguội có `freq = 0` được GET hai lần: lần hai chép nó vào vùng nóng như một bản ghi cache thường (không bật cờ bản sao, không có `home`), ô trỏ sang bản mới với `freq` bằng 1; lần ba không phát `Read`. Bản trên SSD thành rác: không ô nào còn trỏ tới nó.
  6. PUT và DELETE nhóm cache trên key đang có ô nguội: không phát `Read`; mọi ô cache nguội cùng tag trong chuỗi bucket bị gỡ; GET sau đó trả bản mới (sau PUT) hoặc `NOT_FOUND` (sau DELETE).
  7. GET một bản ghi cache nguội mà lần đọc hỏng hoặc `ReadDone` mang lỗi: đọc lại đúng một lần, `read_retries` tăng 1. Vẫn hỏng (đĩa giả dựng tay): ô bị gỡ và GET coi như không có bản ghi đó. Nhóm cache không bao giờ nhận `ERR_CORRUPT`.
  8. Bộ đệm đang mở của các dòng C tính vào `ram_segs`; bộ đệm đọc của việc thu hồi segment cache thì không (`architecture.md` mục 8.1). Số segment RAM rỗi bằng 0 mà cả hai hàng đều không có segment nào giải phóng được: bộ đệm dòng C có `fill` lớn nhất được đóng và ghi sớm, dù chưa đầy.
- **Bất biến liên quan:** INV-2, INV-3, INV-15, INV-23.
- **Review:** không cần.
- **Phụ thuộc:** T-5.1.

### T-5.3 Hết hạn nguyên segment

- **Mục tiêu:** Segment có mọi bản ghi đã hết hạn được trả mà không ghi byte nào.
- **Đọc trước:** `architecture.md` mục 6.1 (`remove_where`), 6.3, 7.3, 7.4, 11.2, 15, 18.
- **Nghiệm thu:**
  1. Segment C0 có `max_expire` đã qua: một `Read` đọc cả segment, mọi ô trỏ vào nó bị gỡ, segment về `Free`, có đúng một `Trim` cho cả segment, không có `Write`. `cseg_freed_expired` tăng 1. Việc này chạy ngay trong `tick`, không chờ thiếu chỗ SSD.
  2. Segment của C7 không bao giờ hết hạn theo cách này.
  3. Segment còn `Write` đang bay không được xét hết hạn hay đẩy. Nó chỉ được xét sau khi `WriteDone` của nó đã về; khi đó ảnh đã bị bỏ, nên việc duyệt luôn bắt đầu bằng một `Read` cả segment. Segment cũng không về `Free` khi còn `Read` của việc nền đang đọc nó.
  4. Việc này tôn trọng `TICK_BUDGET` và tiếp tục ở `tick` sau.
  5. Sau khi segment được trả và dùng lại, không ô nào còn trỏ vào nội dung cũ.
  6. Bản ghi còn sống mà khoá của nó đang bị giữ (GET nguội đang chờ `Read` trên key đó) được bỏ qua và xét lại sau. Ô không đổi cho tới khi GET trả lời. Segment chỉ về `Free` sau khi mọi bản ghi như vậy đã được xử lý.
  7. Trước khi duyệt, phần bộ đệm từ `fill` của segment trở đi được đặt về 0 (`architecture.md` mục 7.4). Test: một segment đóng sớm khi chưa đầy, nằm trên vùng còn bản ghi hợp lệ của lần dùng trước (`SimDisk::poke`), được thu hồi trong một lượt duyệt và không gọi `remove_where`. Việc duyệt là đủ khi số bản ghi đã thăm bằng `rec_total` của segment. Thiếu, hoặc `ReadDone` mang lỗi, thì đọc lại đúng một lần và duyệt lại từ đầu. Test: lần đọc đầu có `total_len` của một bản ghi 2 048 byte bị lật thành 0 (test tự đưa `ReadDone`); mọi ô trỏ vào segment vẫn được gỡ, `read_retries` tăng 1, `remove_where` không được gọi. Vẫn thiếu sau khi đã đọc lại (đĩa giả dựng tay): `remove_where` gỡ mọi ô nhóm cache có mã segment trong địa chỉ bằng segment này (ô có khoá đang bị giữ thì chờ khoá nhả rồi mới gỡ); `err_corrupt` tăng 1 nếu nguyên nhân là dữ liệu không hợp lệ, `err_read` tăng 1 nếu là `ReadDone` mang lỗi; rồi segment mới được trả. Sau đó không ô nào còn trỏ vào nó.
- **Bất biến liên quan:** INV-5, INV-7, INV-24.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-5.2.

### T-5.4 Đẩy khi thiếu chỗ và các mức dự trữ

- **Mục tiêu:** SSD không bao giờ đầy vì nhóm cache; nhóm bền luôn có phần dự trữ.
- **Đọc trước:** `architecture.md` mục 6.3, 7.1, 7.2, 7.3, 7.4, 11.3; `invariants.md` INV-16.
- **Nghiệm thu:**
  1. Số segment rỗi không lớn hơn `LOW_WATER`: segment hết hạn được xử lý trước, rồi tới segment cache đã đóng có `seg_seq` nhỏ nhất trong mọi dòng C. Việc đẩy lặp tới khi số rỗi vượt `LOW_WATER + LOW_WATER_SLACK`, hoặc không còn segment cache đã đóng nào.
  2. Bản ghi còn sống, chưa hết hạn, có `freq >= 1` trong segment bị đẩy được chép sang segment đang mở của dòng C với `freq` giảm 1, tối đa `REINSERT_MAX_PCT` phần trăm cỡ segment; mọi ô còn lại trỏ vào segment bị gỡ. Segment về `Free`, có `Trim`. `cseg_freed_evicted` tăng 1; `cseg_reinsert_bytes` tăng đúng số byte đã chép.
  3. Bản ghi được chép vào dòng ứng với hạn còn lại hiện tại, có thể khác dòng cũ. Hạn còn lại dưới `MIN_SSD_TTL`: không chép, ô bị gỡ.
  4. Ghi cache gấp 10 lần dung lượng SSD: số segment đang dùng không bao giờ vượt `ssd_segs`; dòng C không bao giờ được cấp segment khi số rỗi không lớn hơn `RESERVE_PUT`.
  5. SSD đầy dữ liệu cache, một lệnh PUT bền tới: lệnh thành công ngay nhờ phần dự trữ, và việc đẩy segment cache đưa số rỗi về trên `LOW_WATER` sau đó.
  6. `check_invariants` mở rộng INV-16 cho dòng C: mọi segment dòng C đang dùng có `free_at_alloc > reserve_at_alloc`, với `reserve_at_alloc` là `RESERVE_PUT` lúc cấp (hai trường của `SegMeta`, `architecture.md` mục 7.1).
  7. Bản ghi còn sống trong segment bị đẩy mà khoá của nó đang bị giữ được bỏ qua và xét lại sau. Segment chỉ về `Free` sau khi mọi bản ghi như vậy đã được xử lý.
  8. Segment bị đẩy mà số bản ghi đã thăm vẫn nhỏ hơn `rec_total` sau khi đã đọc lại một lần: xử lý như ở T-5.3 nghiệm thu 7 (`remove_where`, `err_corrupt` tăng 1, rồi mới trả segment).
  9. Segment bị đẩy chứa bản cũ của một bản ghi cache đã được chép lên vùng nóng (T-5.2 nghiệm thu 5): bản cũ không còn sống nên không được chép. Sau khi segment được trả, GET key đó trả đúng value từ RAM và không phát `Read`.
- **Bất biến liên quan:** INV-7, INV-16, INV-24.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-5.3.

### T-5.5 Kịch bản mô phỏng

- **Mục tiêu:** Mô phỏng phủ dòng cache trên SSD.
- **Đọc trước:** `sim.md` mục 4, 6.7, 8, 10.
- **Nghiệm thu:**
  1. Kịch bản `cache-ssd`: 64 segment SSD, `ram_segs = 32`, value phần lớn từ 2 đến 8 KiB, số bước mỗi seed đủ để RAM quay vòng ít nhất ba lần, TTL từ 1 giây đến 2 ngày, đồng hồ nhảy mạnh, lật bit khi đọc, đọc lỗi, crash, có chế độ ép trùng tag; lệnh nhóm bền chỉ chiếm vài phần trăm, để D0 không lấn hết 64 segment (`sim.md` mục 5). Việc này đổi `DEFAULT_SCENARIO` thành `cache-ssd` trong cùng commit (`sim.md` mục 7).
  2. `emberkv-sim --seeds 0..5000 --scenario cache-ssd` in `PASS 5000`.
  3. Lỗi cấy (`sim.md` mục 10): mỗi lỗi dưới đây là một file vá `crates/emberkv-sim/mutants/T-5.5-<chữ>.patch` với `# scenario: cache-ssd` và `# seeds: 1000`; các bất biến trong ngoặc là dòng `# expect:` của nó. `scripts/mutants.sh T-5.5` in `MUTANTS OK 4/4`. (a) trả segment hết hạn mà không gỡ ô (INV-7); (b) PUT cache chỉ gỡ ô nguội cùng tag đầu tiên thay vì tất cả (INV-8, INV-3 hoặc INV-6); (c) khi đẩy một segment cache, chép bản ghi sang segment mới mà không cập nhật ô (INV-7); (d) dòng cache lấy segment trong phần dự trữ của nhóm bền (INV-16).
- **Bất biến liên quan:** INV-3, 4, 5, 7, 8, 13, 16.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-5.4.

### T-5.6 Phát lại trace và đo H2, H3

- **Mục tiêu:** Hai con số quyết định phần cache của thiết kế.
- **Đọc trước:** `design.md` mục 6; `architecture.md` mục 4.1 (`wall_floor`), 17, 19.
- **Nghiệm thu:**
  1. `emberkv-bench trace --file <đường dẫn>` đọc trace cache công khai của Twitter và phát lại `get`, `set`, `delete` vào nhóm cache. Nguồn trace là kho `github.com/twitter/cache-trace`: trace nén bằng zstd, dạng CSV; có mẫu nhỏ trong thư mục `samples` của kho đó; bản đầy đủ tải từ CMU PDL hoặc SNIA, rất lớn nên chỉ lấy một cụm. File được giải nén trước bằng lệnh `zstd` của hệ thống (cài ở `README.md` bước 1); `emberkv-bench` chỉ đọc CSV đã giải nén và không thêm thư viện giải nén nào (luật R5). Theo mô tả lúc viết gói, mỗi dòng gồm: thời điểm, key, cỡ key, cỡ value, client, lệnh, TTL. Cột của trace phải được kiểm với README của kho đó trước khi viết trình đọc. Test đọc một đoạn mẫu vài dòng, tự soạn theo đúng các cột đã kiểm và viết ngay trong test.
  2. `scripts/bench.sh h2`: in H2 = `ssd_bytes_c / client_bytes_cache`, tính trên hiệu số bộ đếm giữa đầu và cuối lần phát lại.
  3. `scripts/bench.sh h3`: in H3 = `cseg_freed_expired / (cseg_freed_expired + cseg_freed_evicted)`, tính trên cùng giai đoạn.
  4. Mỗi phép đo chạy hai lần: bật và tắt việc chia lớp TTL (tắt nghĩa là mọi bản ghi vào C7). Ngưỡng của H2 và H3 áp cho lần chạy bật chia lớp TTL.
  5. Báo cáo ghi tên cụm trace, đoạn đã dùng, `k`, cỡ RAM, cỡ SSD, tỷ lệ request bị bỏ qua, kết quả cả hai lần, và chạy trên WSL2 hay Linux trực tiếp trên máy.
  6. `emberkv-server run --wall-scale <k>`: `wall_s` đưa vào lõi tiến nhanh gấp `k` lần kể từ lúc khởi động. Cờ này chỉ để đo, và chỉ dùng trên kho tạo riêng cho phép đo. Test: với `--wall-scale 60`, một bản ghi cache có `ttl_s = 120` còn đọc được sau 1 giây thật và là `NOT_FOUND` sau 3 giây thật.
  7. `emberkv-bench trace --speed <k>` phát lại nhanh gấp `k` lần theo cột thời điểm. H2 và H3 đo với cùng `k` ở server và ở máy phát.
  8. Phép đo dùng 24 giờ đầu của một cụm có TTL. Request có value lớn hơn `VAL_MAX` bị bỏ qua, và `emberkv-bench trace` in tỷ lệ request bị bỏ qua.
- **Bất biến liên quan:** không có.
- **Review:** không cần.
- **Phụ thuộc:** T-5.5.

## Cổng chặng

- `scripts/check.sh` in `CHECK OK`.
- `scripts/sim.sh full` qua với các dòng dưới.
- sim-full: 100000 cache-ssd
- sim-full: 20000 cold-read
- sim-full: 20000 durable-basic
- sim-full: 20000 cache-ram
- `scripts/mutants.sh T-5.5` in `MUTANTS OK 4/4`.
- Phép đo H2 đã chạy và có trong báo cáo đóng chặng (ngưỡng: không lớn hơn 0,6, ở lần chạy bật chia lớp TTL).
- Phép đo H3 đã chạy và có trong báo cáo đóng chặng (ngưỡng: không nhỏ hơn 70%, ở lần chạy bật chia lớp TTL).
- Review T-5.1, T-5.3, T-5.4, T-5.5 đạt.

## Rủi ro và điều cần người quyết

- **H2 hoặc H3 `TRƯỢT` hay `CHƯA KẾT LUẬN`.** Kết quả đó không chặn việc đóng chặng. Không đổi ngưỡng sau khi đã thấy số. Ghi kết quả thật vào báo cáo đóng chặng; người quyết chấp nhận, hoặc mở `D-n` bàn về `MIN_SSD_TTL`, điều kiện `freq`, hoặc số lớp TTL.
- **Trace không có TTL hoặc TTL quá dài.** Khi đó H3 không có ý nghĩa với cụm ấy. Chọn cụm khác và ghi lý do. Không có cụm nào hợp thì ghi H3 là `CHƯA KẾT LUẬN`.
- **Trace là dữ liệu tải về.** Không commit vào repo (luật R11 và `.gitignore`).
- **Kho đã chạy với `--wall-scale` không dùng lại được.** `wall_floor` của nó đã vượt đồng hồ thật. Tạo kho mới cho mỗi lần đo.
