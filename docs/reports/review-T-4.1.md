# Review T-4.1

- **Commit:** `413baa7` (T-4.1: GET nguội). Phạm vi `git show 413baa7`.
- **Cổng chạy lại:** không chạy lại toàn bộ cổng của tác giả (đã qua). Chỉ chạy `cargo test -p emberkv-core cold` (36 test) và `cargo test -p emberkv-sim --test stage4_get` (3 test), kèm các test biên bổ sung tạm và thử nghiệm cấy lỗi (đã khôi phục sạch về `HEAD`).
- **Kết luận:** **T-4.1 ĐẠT.** Không có `CHẶN` (không vi phạm hợp đồng, tiêu chí nghiệm thu hay bất biến liên quan).

## Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách kiểm chứng / tái hiện |
|---|---|---|---|---|
| 1 | NÊN SỬA | `check.rs:322-352`, `check.rs:236-252` | Trong `check_chain`, khi segment D0 nguội đi qua `skip_cold`, hàm trả `epoch = last.map_or(0, \|(_, epoch)\| epoch)` thay vì tận dụng `header.epoch` đã giải mã từ 64 byte đầu trên đĩa ngay phía trên. Khi segment 0 (mở ở epoch 5) bỏ ảnh, `last` chuyển sang segment 1 có `epoch = 0`, nên phép kiểm "epoch không giảm" của INV-11 tại đầu segment 1 bị yếu đi so với trước commit (khi segment 0 còn ảnh). Hợp đồng T-4.1 chỉ đòi `skip_cold` kiểm tính liên tục LSN từ `SegMeta`, nên không phải `CHẶN`; tuy vậy truyền `header.epoch` vào `skip_cold` và trả `last.map_or(0, \|(_, e)\| e).max(header.epoch)` chặt hơn miễn phí (không tốn thêm I/O). | Đã chạy test tạm trên `cold_rig()` (segment 0 nguội có `header.epoch = 5`): ghi lại toàn bộ bản ghi ở segment 1 sang `epoch = 3` (đủ CRC), gọi `check_chain` ở cả `Depth::Full` và `Depth::Quick` đều trả `Ok(())`. |
| 2 | GHI CHÚ | `ops.rs:782-785`, `ops.rs:620`, `ops.rs:685`, `check.rs:726-731` | Code ở cả bốn điểm đều đúng hợp đồng, nhưng bốn lỗi cấy tinh vi vào các nhánh này đều lọt qua `cargo test -p emberkv-core cold` và `stage4_get` (xem mục "Lỗi cấy tự đặt"): (a) `release_lock` trước `reply` trong `finish_get` chưa bị bắt vì test xếp hàng hiện chỉ xếp `GetCold`/`WriteDur` sau `GetCold`, không có lệnh trả lời tức thời (ví dụ GET trúng RAM cùng tag); (b) không có test kết hợp ứng viên `Damaged` trong ảnh SSD với ứng viên `Cold` cùng `(bucket, tag)`; (c) không có test `ReadDone` trả bản ghi hợp lệ nhưng sai `class`; (d) không có test `check_invariants` kiểm bản ghi nguội có `total_len` vượt `meta.fill` nhưng vẫn nằm trong `cold_range` và `SEG_SIZE`. | Đã cấy từng lỗi một và chạy hai lệnh test (bảng bên dưới). |
| 3 | GHI CHÚ | `STATE.md:1-30` | Commit `413baa7` không cập nhật `docs/STATE.md` (file vẫn ở trạng thái chặng 3, chưa có dòng `T-4.1` ở `REVIEW` theo mục 6 của `process/PROCESS.md`). Nhiều khả năng vì nhánh `task/T-4.1` tách ngay sau `0b8609b` khi chưa có commit `stage-3: close` / `stage-4: open`. | `git show --stat 413baa7`, `git log --oneline -n 5`, đọc `STATE.md`. |

## Các điểm đã soát kỹ và thấy đúng

- **Vòng đời của GET đang chờ (khoá và trả lời đúng một lần trên mọi đường):**
  - Đọc khớp chưa hết hạn (`ops.rs:713-724`): `bump_freq`, tăng `hit_ssd_durable`, `finish_get` gỡ `op` khỏi `ops`, phát `Reply`, rồi gọi `release_lock`.
  - Đọc khớp đã hết hạn tại `ReadDone` (`ops.rs:714-717`): dùng `now.wall_s` đã kẹp qua `self.store_time(now)` trong `shard.rs:212` (đã kiểm chứng bằng test vặn lùi đồng hồ giữa `Request` và `ReadDone`: vẫn hết hạn theo `wall_floor`). Gỡ ô bằng `drop_slot` (hạ `rec_live`), tăng `miss_durable`, trả `NOT_FOUND` (kể cả khi `bad_seen = true`, đúng INV-8 vì đã xác định đúng bản ghi của key), nhả khoá đúng một lần.
  - Bản ghi hỏng, lỗi I/O (`IoError::Os` / `ShortRead`), bộ đệm sai độ dài (`ops.rs:677-712`): `buf.len() != cold_range(cur, slot.span()).1 as usize` được xếp vào `ColdRead::Invalid` trước khi giải mã nên không đọc quá cuối bộ đệm và không hoảng loạn; không đường nào phát `Fatal`.
  - `ConnClosed` (`ops.rs:1164-1177`): `forget_conn` đặt `conn = None` cho cả `Queued` lẫn `GetCold`; thao tác chạy tới cùng, vẫn cập nhật `freq` và bộ đếm, bỏ `Reply`, vẫn gọi `release_lock`.
  - `Shutdown` (`shard.rs:188-192`, `shard.rs:267-272`): `stop_if_drained` chỉ chuyển sang `Stopped` khi `self.ops.is_empty()`. Đã kiểm chứng thêm trường hợp có một `GetCold` khác (trên kết nối còn mở) xếp hàng sau `GetCold` (trên kết nối đã đóng) lúc nhận `Shutdown`: lệnh đầu không phát `Reply`, lệnh sau chạy tiếp và nhận đủ value, rồi shard mới phát `Stopped`.
  - `Fatal` (`shard.rs:170-172`): `handle` bỏ qua mọi sự kiện ngay đầu hàm khi `Phase::Stopped`, kể cả `ReadDone` đang bay.
  - `IoId` lạ hoặc muộn (`io.rs:76-89`, `shard.rs:209-211`): `IoTable` dùng chỉ số 32 bit + thế hệ 32 bit tăng khi `take`; id lạ/cũ trả `None` và bị bỏ qua hoàn toàn (không chạm `wall_floor`, `ops`, hay `stats`).
- **Quy tắc đọc lại, bộ đếm, và `ERR_CORRUPT` vs `NOT_FOUND`:**
  - Duyệt mọi ứng viên trong RAM trước (`ops.rs:574-603`): đã kiểm chứng bằng test đặt ô `Cold` đứng trước ô `Same` trong RAM — GET trả value từ RAM ngay, không phát `Read`, không giữ khoá.
  - Đúng một lần đọc lại cho mỗi ứng viên nguội (`reread` đặt `true` khi hỏng/lỗi lần đầu và đặt lại `false` ở `ops.rs:755-757` khi sang ứng viên kế).
  - Bộ đếm: `ssd_reads_get` tăng tại duy nhất `issue_get_read` (gồm cả lần đọc lại); `read_retries` tăng ở nhánh đọc lại; sau lần đọc thứ hai chỉ tăng đúng một trong hai `err_read` (khi `Err(_)`) hoặc `err_corrupt` (khi sai độ dài / giải mã lỗi), không bao giờ cả hai; `ERR_CORRUPT` không tăng `miss_durable` hay `hit_ssd_durable`.
  - `Candidate::Damaged` chỉ áp cho bản ghi nhóm bền trong ảnh segment SSD (`!slot.addr().seg().is_ram_only()`); ảnh `RAM_NEW`/`RAM_HOT` vẫn là `Candidate::Other`; `bad_seen` từ bước quét RAM được truyền vào `Pending::GetCold` (đã xác minh bằng test bổ sung kết hợp `Damaged` + `Cold`: key không có trả `ERR_CORRUPT`, key nguội khớp vẫn trả value).
  - Năm bộ đếm mới (`hit_ssd_durable`, `ssd_reads_get`, `read_retries`, `err_corrupt`, `err_read`) có mặt đủ và đúng thứ tự bảng mục 19 ở cả ba chỗ trong `stats.rs`, test liệt kê trong `ops.rs:1868-1889`, và `stage4_get.rs:160-175`.
- **Ô di chuyển / biến mất và giữ segment giữa submit và `ReadDone`:**
  - `GetCold` giữ khoá `(bucket, tag, Class::Durable)` từ trước `Read` đầu tiên tới sau `Reply`. Mọi lệnh cùng khoá xếp hàng; việc nền trong `ram.rs:497-513` (`inspect`) và `ram.rs:688-701` (`clear_where`) đều kiểm `locks.is_held(lock_key(b, tag, class))` nên không gỡ/chuyển ô và không trả segment đang chứa bản ghi cùng khoá.
  - `index.rs:297-360`: `insert` và `remove` của các key khác tag trong cùng bucket không bao giờ dời các ô đang tồn tại, nên thứ tự duyệt tương đối quanh `cur` không đổi.
  - Ở chặng 4 (và các chặng sau theo INV-12 + INV-24), segment SSD còn ô trỏ vào không thể bị thu hồi hay dùng lại khi khoá đang giữ. Ngay cả trong tình huống giả định `cur` biến mất khỏi chỉ mục, `ops.rs:671-677` tìm lại `slot` trước khi giải mã nên sẽ không chấp nhận byte đọc về mà đi vào `next_cold` → `finish_get` để nhả khoá và trả lời sạch.
- **Số học `cold_range` và `decode_cold` (`segtab.rs:44-66`):**
  - `first_block = addr.offset() / BLOCK * BLOCK`, `len = (u32::from(span) + 1) * BLOCK`: `span <= 255` nên `(span + 1) * 4096 <= 1 MiB` không tràn `u32`; `ssd_offset` tính trên `u64` với `seg_id < 2^23` nên không tràn `u64`.
  - Đã kiểm chứng bằng test bổ sung cho bản ghi bền lớn nhất (`KEY_MAX = 255`, `VAL_MAX = 8192`, `total_len = 8480`) tại các offset `64` (`span = 2`), `4088` (`span = 3`, vắt 4 khối), `4096` (`span = 2`), và `SEG_SIZE - 8480` (`span = 2`, kết thúc đúng `SEG_SIZE`, vùng đọc không vượt `SEG_SIZE`); bản ghi kết thúc đúng cuối khối (`off = 64, len = 4032 → span = 0`; `off = 4096, len = 4096 → span = 0`; `off = 4088, len = 4104 → span = 1`); bộ đệm ngắn hơn `off % BLOCK` trả `TooShort`; bản ghi vượt `SEG_SIZE` bị `SEG_SIZE.saturating_sub(addr.offset())` chặn lại thành `BadLength`.
- **So sánh `check.rs` trước và sau commit:**
  - Với ô có ảnh trong RAM: giữ nguyên toàn bộ phép kiểm trước đây **và chặt hơn** nhờ `check_found` (`check.rs:673-700`) kiểm thêm `slot.span() == span_of(offset, total_len)` cho cả `Full` lẫn `Quick`.
  - Với ô nguội (`meta.image.is_none()`): chỉ chấp nhận khi `!ram_only && state == Sealed && !seg.is_ram_only()` (mọi trường hợp khác, kể cả `Open`, `PendingFree`, hay kho `ram_only`, đều báo `INV-7`). `Full` đọc qua `cold_range` + `decode_cold` và kiểm `rec.total_len <= meta.fill - offset`; `Quick` đọc đầu bản ghi + `home` + key và kiểm qua `read_head` + `check_found` (gồm cả `span`). `INV-8` kiểm trùng `(class, key)` xuyên suốt cả RAM lẫn nguội bằng `Cow<[u8]>`. `INV-18` (`check_on_disk`) vẫn chạy cho ô bền nguội và kiểm `disk.is_stable`.
  - `check_chain`: segment D0 nguội đòi `want == Sealed && durable >= fill`, đọc 64 byte đầu từ đĩa kiểm `seg_id`, `chain_seq`, `next_seg`, vẫn chạy `check_synced`, và kiểm tính liên tục LSN qua `skip_cold` (trừ điểm giảm độ chặt của `epoch` nêu ở phát hiện #1).
- **Ba file vá lỗi cấy làm mới (`T-2.6-b.patch`, `T-2.6-c.patch`, `T-2.6-d.patch`):**
  - Đều giữ nguyên lỗi cấy gốc: `b` coi mọi ứng viên trùng tag đọc được từ RAM là khớp key (`INV-2`); `c` tắt kiểm hạn bằng `false && is_expired(...)` (`INV-5`); `d` bỏ `self.index.remove(probe, addr)` trong `drop_slot` (`INV-7` — tuy `get` giờ cũng gọi `drop_slot` khi hết hạn nhưng vẫn trả `NotFound` nên không đổi bất biến kỳ vọng).
  - Đã kiểm bằng `git apply --check`: cả 10 file `.patch` trong `crates/emberkv-sim/mutants/` đều áp sạch trên `413baa7`.
- **Phạm vi và quy tắc khác:** Mọi file chạm nằm đúng "Chạm file" của T-4.1 cộng `crates/emberkv-sim/mutants/`; `#[allow(dead_code)] // T-4.2` đặt đúng trên `drop_image` (`segtab.rs:526`); không `unwrap`/`expect`/`panic!` trên đường dữ liệu ngoài; không vi phạm R4.

## Lỗi cấy tự đặt

Mỗi lỗi được cấy riêng lẻ vào mã mới của `413baa7`, chạy `cargo test -p emberkv-core cold` và `cargo test -p emberkv-sim --test stage4_get`, rồi khôi phục về `HEAD`:

| # | Vị trí | Lỗi cấy | Kết quả | Bị bắt bởi |
|---|---|---|---|---|
| 1 | `ops.rs:782-785` | Trong `finish_get`, gọi `release_lock` **trước** `reply` | **SỐNG SÓT** (36/36 + 3/3 qua) | — (xem phát hiện #2) |
| 2 | `ops.rs:620` | Khởi tạo `Pending::GetCold` với `bad_seen: false` thay vì `bad_seen` từ bước quét RAM | **SỐNG SÓT** (36/36 + 3/3 qua) | — (xem phát hiện #2) |
| 3 | `ops.rs:685` | Trong `get_read_done`, bỏ kiểm `rec.class == probe.class` (chỉ so `rec.key`) | **SỐNG SÓT** (36/36 + 3/3 qua) | — (xem phát hiện #2) |
| 4 | `ops.rs:714` | Trong `get_read_done`, xét hạn theo `arrived.wall_s` thay vì `now.wall_s` | **BỊ BẮT** | `ops::cold_tests::a_cold_record_expires_by_the_clock_at_the_end_of_the_read` |
| 5 | `ops.rs:756` | Trong `next_cold`, quên đặt lại `*reread = false` khi chuyển sang ứng viên nguội kế tiếp | **BỊ BẮT** | `ops::cold_tests::every_candidate_gets_a_second_read_of_its_own` |
| 6 | `segtab.rs:64` | Trong `decode_cold`, bỏ chặn `SEG_SIZE.saturating_sub(addr.offset())` (chỉ dùng `in_buf`) | **BỊ BẮT** | `segtab::tests::decode_cold_stops_at_the_end_of_the_segment` |
| 7 | `check.rs:726-731` | Trong `read_cold` (`Depth::Full`), bỏ kiểm `rec.total_len > room` (vượt `meta.fill`) | **SỐNG SÓT** (36/36 + 3/3 qua) | — (xem phát hiện #2) |

## Chưa kiểm được

- Toàn bộ cổng của tác giả (`scripts/check.sh`, `scripts/sim.sh quick`, `scripts/mutants.sh`): không chạy lại theo yêu cầu review (và `mutants.sh` tạo bản sao ngoài thư mục làm việc).
- Hành vi tương tác giữa GET nguội với đọc xác minh khi PUT/DELETE bền đè key nguội (thuộc T-4.2) và với đẩy ảnh D0 tự động / bản sao nóng / kiểm INV-24 trong `check.rs` (thuộc T-4.3).
