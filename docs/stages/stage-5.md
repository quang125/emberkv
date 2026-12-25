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

Sáu việc, làm lần lượt từ T-5.1 đến T-5.6. Quy ước chung của chặng này:

- Quy ước về `pub`, derive và tiêu chí chạy bằng lệnh giống chặng 4 (`docs/stages/stage-4.md`, đầu mục "Việc"). Hàm chỉ dùng trong lõi thì là `pub(crate)`; hợp đồng ghi rõ chỗ đó.
- Unit test của lõi dùng `D0Rig` (`shard.rs`, module `testkit`) và nằm trong file nguồn. Test cần đĩa giả đặt ở `crates/emberkv-sim/tests/stage5_*.rs` và dùng `Harness` (hoặc một trình điều khiển nhỏ trên `SimDisk` như `stage4_verify.rs` khi test cần tự đưa `ReadDone` hay đảo thứ tự I/O).
- Việc nào thêm bộ đếm thì sửa cả ba chỗ trong `stats.rs` (`stats_fields!`, mảng `NAMES`, test `render`) và test liệt kê tên trong `ops.rs`, theo đúng thứ tự bảng ở `architecture.md` mục 19. Tám bộ đếm ghi "Từ chặng 5" (`hit_ssd_cache`, `ssd_bytes_c`, `ram_drop_short_ttl`, `ram_drop_no_space`, `ram_to_ssd`, `cseg_freed_expired`, `cseg_freed_evicted`, `cseg_reinsert_bytes`) được thêm ở việc đầu tiên dùng tới chúng.
- Quy tắc chung cho I/O dòng C (`architecture.md` mục 7.3, 18; D-15): `IoId` lạ bị bỏ qua; `WriteDone` hoặc `ReadDone` về cho segment đã mang `seg_seq` khác bị bỏ qua; bộ đệm của `ReadDone` có độ dài khác độ dài yêu cầu được coi là dữ liệu không hợp lệ (không đọc quá cuối bộ đệm, không hoảng loạn); lỗi của `CacheWrite` luôn là `Fatal` (không thử lại).
- Vòng đời và crash (`architecture.md` mục 4.2, 13.2, 13.3, 13.5; INV-4): ở chặng 5 chưa có checkpoint, nên `Shutdown` vẫn chỉ làm bước 1, 2 và 6 của mục 13.3 (`stop_if_drained` chờ `ops.is_empty()` rồi phát `Stopped`, không chờ ghi nốt dòng C); mọi thao tác `GetCold` nhóm cache đang chờ nằm trong `ops` nên vẫn chạy tới cùng và trả lời trước `Stopped`. Khi mở lại sau crash (kể cả khi segment dòng C bị ghi dở), `recover` dựng `Index` và `SegTab` mới chỉ từ chuỗi D0, bỏ qua mọi segment có `stream != D0` (và mọi bản ghi cache có `lsn = 0 < want` không bao giờ kích hoạt D-25), rồi `Trim` mọi segment còn lại: nhóm cache rỗng hoàn toàn và `cstreams` khởi tạo trống (INV-4).
- File vá lỗi cấy cũ (`T-2.6-*`, `T-3.5-*`, `T-4.4-*`) không còn áp được sau khi mã đổi thì được làm mới, giữ nguyên ý của lỗi (`sim.md` mục 10).

### T-5.1 Nhận bản ghi cache xuống SSD

- **Mục tiêu:** Việc đẩy khỏi RAM đưa bản ghi đủ điều kiện vào đúng dòng C.
- **Đọc trước:** `architecture.md` mục 7.2, 8.1, 8.3, 8.4 (các dòng "kho có SSD"), 11.1; `formats.md` mục 7.2, 7.3.
- **Chạm file:** file mới `crates/emberkv-core/src/cstream.rs`, `crates/emberkv-core/src/lib.rs`, `ram.rs`, `shard.rs`, `check.rs`, `stats.rs`, `ops.rs` (cập nhật danh sách bộ đếm trong test); `crates/emberkv-sim/tests/stage5_admit.rs` (file mới).
- **Hợp đồng:**

```rust
// lib.rs
pub mod cstream;

// cstream.rs
/// Số dòng cache trên SSD: C0..C7 (`formats.md` mục 7.2).
pub const C_STREAMS: usize = 8;
/// Chỉ số của dòng C7 (không có hạn).
pub(crate) const C_NO_EXPIRY: usize = 7;

/// Trạng thái tám dòng cache trên SSD của một shard.
#[derive(Debug, Default)]
pub struct CacheStreams {
    /// Segment đang mở của từng dòng C0..C7; `None` khi dòng chưa có bản ghi nào.
    pub(crate) open: [Option<SegId>; C_STREAMS],
}

impl CacheStreams {
    pub fn new() -> CacheStreams;
    /// Segment đang mở của dòng `C(class)` (`0..=7`).
    pub fn open_seg(&self, class: u8) -> Option<SegId>;
}

// cstream.rs (trên Shard)
impl Shard {
    /// Lớp TTL cho bản ghi có `expire_at` tại thời gian kho `wall`: `None` nếu hạn còn lại dưới `MIN_SSD_TTL`.
    pub(crate) fn cache_ttl_class(&self, expire_at: u32, wall: u32) -> Option<u8>;
    /// Nhận bản ghi cache (đang ở `addr` trong RAM, khoá đang rỗi, chưa hết hạn) xuống dòng C.
    /// Đổi ô sang địa chỉ mới với `freq = 0`, cập nhật `rec_live` và tăng `ram_to_ssd`.
    /// Không đủ hạn hoặc không cấp được segment: gỡ ô (`unlink`), ghi `h` vào `ghost`, tăng
    /// `ram_drop_short_ttl` hoặc `ram_drop_no_space`.
    pub(crate) fn admit_cache(&mut self, h: KeyHash, probe: Probe, addr: Addr, rec: &OwnedRec, now: Time);
    /// Nối `spec` vào segment đang mở của dòng `class` (mở mới bằng `alloc_ssd` nếu chưa có, tăng `segs_opened`).
    /// Ở T-5.1, trả `None` (không đổi gì) nếu segment đang mở đã đầy hoặc `alloc_ssd` trả `None`.
    pub(crate) fn append_cache(&mut self, class: u8, spec: &RecordSpec, now: Time) -> Option<Addr>;
}

// shard.rs
pub struct Shard { /* thêm trường */
    pub(crate) cstreams: CacheStreams,
}
impl Shard {
    /// Trạng thái dòng cache trên SSD, để test và công cụ kiểm tra.
    pub fn cstreams(&self) -> &CacheStreams;
}
```

  - **Đường đi từ `ram.rs` (`evict_record`, `architecture.md` mục 8.3, 8.4):**
    - Bản ghi ở `RAM_NEW` (sống, khoá rỗi, chưa hết hạn):
      1. `freq == 0`: `unlink`, `ghost.insert(h)`, `ram_drop_cold += 1` (không bao giờ xuống SSD dù hạn dài).
      2. `freq >= HOT_ENTRY_FREQ` (2): gọi `copy_to_hot(..., HOT_ENTRY_NEW_FREQ, now)`. Thành công thì `ram_to_hot += 1`. Thất bại (không cấp được `RAM_HOT`): theo `architecture.md` mục 8.3 (hai dòng cuối của bảng 8.4), nếu `!self.cfg.ram_only` thì gọi `admit_cache`, ngược lại `unlink`, `ghost.insert(h)`, `ram_drop_cold += 1`.
      3. `freq == 1`: nếu `!self.cfg.ram_only` thì gọi `admit_cache`, ngược lại `unlink`, `ghost.insert(h)`, `ram_drop_cold += 1`.
    - Bản ghi ở `RAM_HOT` (sống, khoá rỗi, chưa hết hạn):
      1. `freq >= HOT_KEEP_FREQ` (1): gọi `copy_to_hot(..., freq - 1, now)`. Thành công thì xong. Thất bại thì xử lý như `freq == 0` (`architecture.md` mục 8.1).
      2. `freq == 0`: bản sao nóng nhóm bền thì trỏ về `home` như T-4.3; bản ghi cache thì nếu `!self.cfg.ram_only` gọi `admit_cache`, ngược lại `unlink`, `ghost.insert(h)`, `ram_drop_cold += 1`.
  - **Thứ tự các bước trong `admit_cache` (`architecture.md` mục 11.1):**
    1. Tính `class = cache_ttl_class(rec.expire_at, now.wall_s)`: `expire_at == 0` cho `Some(7)` (`ttl_class(None)`); `expire_at > 0` cho `ttl_class(Some(expire_at.saturating_sub(now.wall_s)))`. Nếu `None` (hạn còn lại dưới `MIN_SSD_TTL`): `unlink(probe, addr)`, `ghost.insert(h)`, `ram_drop_short_ttl += 1`, xong.
    2. Dựng `RecordSpec { lsn: 0, epoch: self.epoch, expire_at: rec.expire_at, class: Class::Cache, tombstone: false, home: None, key, value }` (lấy từ `rec`). Gọi `append_cache(class, &spec, now)`.
    3. `append_cache`: nếu `open[class]` là `Some(seg)` thì thử `segs.append(seg, &spec)`. Nếu `open[class]` là `None` thì gọi `segs.alloc_ssd(Stream::C(class), now)`: hàm này đã kiểm cả `ssd_free > reserve_put()` (`architecture.md` mục 7.2) lẫn `ram_free > 0` (mục 8.1) và ghi `free_at_alloc`, `reserve_at_alloc`. Thành công thì đặt `open[class] = Some(seg)`, tăng `segs_opened += 1`, rồi `segs.append(seg, &spec)`. Ở T-5.1, nếu `open[class]` đã đầy mà bản ghi mới không vừa, trả `None` (T-5.2 thay nhánh này bằng đóng và ghi segment).
    4. Nếu `append_cache` trả `Some(new_addr)`: `total_len = encoded_len(key.len(), value.len(), false)`, gọi `index.replace(probe, addr, new_addr, span_of(new_addr.offset(), total_len))`, rồi `index.set_freq(probe, new_addr, 0)`, `lower_live(addr.seg())`, `raise_live(new_addr.seg())`, `ram_to_ssd += 1`.
    5. Nếu `append_cache` trả `None`: `unlink(probe, addr)`, `ghost.insert(h)`, `ram_drop_no_space += 1`. Không lệnh nào phải chờ.
  - **Khoá theo key:** `admit_cache` chỉ chạy trên bản ghi có khoá đang rỗi (đã kiểm ở `evict_record`), chạy đồng bộ trong cùng lượt `tick` hoặc `handle`, không giữ khoá.
  - **`max_expire`:** `SegTab::append` đã cập nhật `max_expire` bằng `merge_expire` (hạn xa nhất, và 0 khi có bản ghi `expire_at == 0`, nên C7 luôn có `max_expire = 0`).
  - **GET từ bộ đệm đang mở:** segment đang mở có `meta.image = Some(SegImage::Mutable(_))`, nên `Shard::get` và `SegTab::read` đọc thẳng từ RAM, tăng `hit_ram_cache`, không phát `Read`.
  - **Đẩy khẩn (`evict_urgent`):** khi `ram_free == 0`, `alloc_ssd` trả `None` nên `admit_cache` không lấy mất segment RAM đang cần giải phóng; bản ghi rơi vào `ram_drop_no_space`, còn segment nạn nhân vẫn được giải phóng trọn vẹn. Nếu `open[class]` đã tồn tại và còn chỗ thì bản ghi vẫn được nối vào mà không tốn thêm segment RAM.
  - **`check.rs`:** `ram_places` bổ sung từng `Some(seg)` trong `shard.cstreams.open` với trạng thái `(SegState::Open, &[Stream::C(c)])`, để kiểm INV-15 không báo rò ảnh.
  - **Bộ đếm thêm ở việc này (`architecture.md` mục 19):** `ram_drop_short_ttl`, `ram_drop_no_space` (sau `ram_drop_expired`), `ram_to_ssd` (sau `ram_to_hot`).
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
- **Chạm file:** `crates/emberkv-core/src/cstream.rs`, `io.rs`, `segtab.rs`, `ram.rs`, `ops.rs`, `sched.rs`, `shard.rs` (gồm `testkit::D0Rig`), `check.rs`, `stats.rs`; `crates/emberkv-sim/tests/stage4_get.rs` (cập nhật thứ tự bộ đếm khi thêm `hit_ssd_cache`), `crates/emberkv-sim/tests/stage5_cwrite.rs` (file mới).
- **Hợp đồng:**

```rust
// io.rs
pub enum IoPurpose { /* như cũ */
    /// Lệnh ghi một segment cache đã đóng; `seg_seq` dùng để bỏ qua hoàn tất trễ (mục 7.3).
    CacheWrite { seg: SegId, seg_seq: u64 },
}

// cstream.rs
pub struct CacheStreams {
    pub(crate) open: [Option<SegId>; C_STREAMS],
    /// Segment dòng C đã đóng, ảnh `Frozen`, đang chờ `WriteDone` (tính vào `ram_segs`, mục 8.1).
    pub(crate) writing: BTreeSet<SegId>,
    /// Segment dòng C đã ghi xong và đã bỏ ảnh, sắp theo `seg_seq` tăng dần (dùng cho T-5.3, T-5.4).
    pub(crate) closed: BTreeMap<u64, SegId>,
}

impl CacheStreams {
    pub fn has_writing(&self) -> bool;
    pub fn has_closed(&self) -> bool;
}

// cstream.rs (trên Shard)
impl Shard {
    /// Đóng segment `seg` của dòng `C(class)`, chuyển ảnh sang `Frozen`, phát `Write` không kèm `Sync`.
    /// `full = true`: ghi trọn `SEG_SIZE` (mục 11.1 bước 4); `full = false`: ghi `[0, round_up(fill, BLOCK))` (mục 8.1).
    pub(crate) fn flush_cache_seg(&mut self, class: u8, full: bool, out: &mut Vec<Action>);
    /// Khi `ram_free == 0`, cả hai hàng đều không có segment giải phóng được và chưa có `CacheWrite` đang bay:
    /// đóng sớm dòng C đang mở có `fill` lớn nhất (bằng nhau thì mã dòng nhỏ hơn, mục 8.1).
    pub(crate) fn flush_fullest_open_cache(&mut self, out: &mut Vec<Action>) -> bool;
    /// Xử lý `WriteDone(Ok(()))` của `CacheWrite`: bỏ ảnh (`drop_image`) và đưa vào `closed`.
    pub(crate) fn cache_write_done(&mut self, seg: SegId, seg_seq: u64);
}
```

  - **Luồn `out: &mut Vec<Action>` vào đường đẩy:** `evict_tick`, `evict_urgent`, `walk_cursor`, `recheck_parked`, `recheck_one`, `evict_record` (`ram.rs`), `admit_cache`, `append_cache` (`cstream.rs`), `put_cache` và `start_durable` (`ops.rs`) nhận thêm `out: &mut Vec<Action>`. Trong `put_cache`, `evict_urgent` chỉ chạy sau khi mọi phép kiểm từ chối (`urgent_victim`, `index.insert(held)`) đã qua, nên PUT bị từ chối vẫn không đổi trạng thái và không phát `Write` (D-22). Trong `start_durable`, bước 1 đã kiểm `ssd_free > reserve_put` (hoặc `reserve_delete`) và bước 3 chỉ chạy khi `ram_free == 0`, nên `evict_urgent` không bao giờ chạm phần dự trữ của D0 hay lấy mất segment RAM vừa giải phóng.
  - **Khi bộ đệm dòng C đầy (`append_cache`, `architecture.md` mục 11.1 bước 4):**
    1. Nếu `open[class]` là `Some(seg)` và `segs.append(seg, &spec)` trả `None`: gọi `flush_cache_seg(class, true, out)` (đóng `seg`, `open[class] = None`, phát `Write` 1 MiB). Sau đó thử cấp segment mới bằng `alloc_ssd(Stream::C(class), now)`. Nếu không cấp được (`None`): `seg` cũ vẫn tiếp tục ghi xuống SSD (sẽ giải phóng 1 segment RAM khi `WriteDone` về), `open[class]` giữ `None` (không giữ bộ đệm rỗng, nghiệm thu 3), bản ghi mới bị bỏ (`ram_drop_no_space += 1`).
    2. Nếu sau khi nối thành công, `SEG_SIZE - meta.fill < (REC_HDR + KEY_MIN as u32).next_multiple_of(REC_ALIGN)` (40 byte, không còn vừa bản ghi nhỏ nhất): gọi `flush_cache_seg(class, true, out)` ngay, để bộ đệm đầy không nằm giữ RAM chờ bản ghi tiếp.
  - **Các bước của `flush_cache_seg(class, full, out)`:**
    1. Lấy `seg` ra khỏi `open[class]`; gọi `segs.seal(seg)`.
    2. Tính `len = if full { SEG_SIZE } else { meta.fill.next_multiple_of(BLOCK) }`. Đặt `meta.flushed = len` (`meta.durable` giữ nguyên bằng 0 vì không fsync).
    3. Chuyển `meta.image` từ `SegImage::Mutable(buf)` sang `let rc = Rc::new(buf); SegImage::Frozen(Rc::clone(&rc))`.
    4. Thêm `seg` vào `cstreams.writing`, cấp `io = self.io.alloc(IoPurpose::CacheWrite { seg, seg_seq: meta.seg_seq })`, tăng `self.stats.ssd_bytes_c += u64::from(len)`, phát `Action::Write { io, offset: ssd_offset(seg, 0), buf: IoBuf::Shared { buf: rc, start: 0, len } }`. Không phát `Sync`.
  - **Hoàn tất và lỗi của `CacheWrite` (`shard.rs::io_done`):**
    - `WriteDone { result: Err(e), .. }`: `io_done` gọi `self.fail(...)` -> `Action::Fatal` và `Phase::Stopped` (D-15, `architecture.md` mục 18).
    - `WriteDone { result: Ok(()), .. }`: gọi `cache_write_done(seg, seg_seq)`. Kiểm `segs.meta(seg)` còn tồn tại với `meta.seg_seq == seg_seq` và `cstreams.writing.remove(&seg)`; khác đi thì bỏ qua (mục 7.3). Gọi `segs.drop_image(seg)` (nhờ `IoBuf::Shared` đã được lớp điều khiển thả trước khi gửi `WriteDone`, `Rc::try_unwrap` thu hồi bộ đệm về `SegTab::spare` và giảm `ram_used` đi 1), rồi chèn `(seg_seq, seg)` vào `cstreams.closed`.
  - **`SegTab::drop_image` (`segtab.rs`):** nới điều kiện cho riêng `Stream::C(_)`: chấp nhận khi `meta.state == SegState::Sealed && meta.flushed >= meta.fill && meta.image.is_some()` (không đòi `meta.durable >= meta.fill`, vì dòng C không fsync); các dòng bền và CKPT giữ nguyên điều kiện `meta.durable >= meta.fill`.
  - **Đóng sớm khi cạn RAM (`architecture.md` mục 8.1, nghiệm thu 8):** ở cuối `evict_tick`, nếu `self.segs.ram_free() == 0 && self.urgent_victim().is_none() && !self.cstreams.has_writing()`, gọi `self.flush_fullest_open_cache(out)`. Điều kiện `!has_writing()` tránh việc các `tick` liên tiếp trong lúc chờ `WriteDone` đầu tiên đóng oan toàn bộ bảy dòng C còn lại.
  - **GET nguội cho nhóm cache (`ops.rs`, `architecture.md` mục 9.1 bước 4–9, mục 18):**
    - `Shard::get` và `Shard::is_cold` bỏ điều kiện `if durable` / `slot.class() == Class::Durable`: ô nguội của nhóm cache đi vào cùng luồng `Pending::GetCold` và giữ khoá `(bucket, tag, Class::Cache)` từ `Read` đầu tiên tới sau `Reply` (INV-24).
    - `get_read_done`, nhánh `ColdRead::Failed | ColdRead::Invalid` khi `reread == false`: phát lại đúng `Read` đó, `read_retries += 1`, `ssd_reads_get += 1`.
    - `get_read_done`, nhánh vẫn hỏng khi `reread == true`: tăng `err_read` (nếu `Failed`) hoặc `err_corrupt` (nếu `Invalid`), không bao giờ cả hai. Với `probe.class == Class::Cache`: **không** đặt `bad_seen`; xác định ứng viên nguội kế tiếp đứng sau `cur` **trước** rồi gọi `self.unlink(probe, cur)` (`architecture.md` mục 9.1 bước 7); có ứng viên kế thì đọc tiếp, hết thì kết thúc với `Response::NotFound` (`miss_cache += 1`). Nhóm cache không bao giờ nhận `ERR_CORRUPT`.
    - `get_read_done`, nhánh `ColdRead::Match(rec)`:
      - Hết hạn: `self.unlink(probe, cur)`, tăng `miss_cache` (nếu cache) hoặc `miss_durable` (nếu bền), trả `NOT_FOUND`.
      - Còn hạn: `bump_freq(probe, cur)`. Nếu `freq` sau tăng `>= HOT_ENTRY_FREQ` (2): chép vào vùng nóng bằng `copy_to_hot` với `freq = 1` (`HOT_ENTRY_NEW_FREQ`); với nhóm cache đặt `home = None` (bản ghi cache thường, không bật cờ bản sao; `copy_to_hot` hạ `rec_live` của segment C cũ và tăng `rec_live` của `RAM_HOT`, bản trên SSD thành rác); không tăng `ram_to_hot`; không cấp được `RAM_HOT` thì giữ nguyên ô nguội và vẫn trả value từ bộ đệm đọc. Tăng `hit_ssd_cache` (cache) hoặc `hit_ssd_durable` (bền).
    - `next_cold`, khi hết ứng viên và `!bad_seen`: tăng `miss_cache` (cache) hoặc `miss_durable` (bền) theo `probe.class`.
  - **PUT và DELETE nhóm cache trên ô nguội (`ops.rs`, `architecture.md` mục 6.2, D-13, nghiệm thu 6):** `put_cache` và `delete_cache` gỡ mọi `Candidate::Cold` bằng `self.unlink(probe, old)` (để hạ luôn `rec_live` của segment C cũ), không phát `Read`. Nếu có `GetCold` trên cùng khoá đang bay, khoá giữ lệnh PUT/DELETE xếp hàng trong `locks` tới khi `GetCold` trả lời xong.
  - **`check.rs` và `testkit::D0Rig`:**
    - `check.rs::ram_places` thêm mọi segment trong `shard.cstreams.writing` với `(SegState::Sealed, &C_ALL)`.
    - `D0Rig::take_actions` (`shard.rs`) hỗ trợ `IoBuf::Shared` trong `Action::Write` (đọc cửa sổ `[start..start + len)`).
  - **Bộ đếm thêm ở việc này (`architecture.md` mục 19):** `hit_ssd_cache` (ngay sau `hit_ram_durable`, trước `hit_ssd_durable`), `ssd_bytes_c` (ngay sau `ssd_bytes_d0`, trước `ssd_bytes_ckpt`). Cập nhật `stage4_get.rs` ở chỗ kiểm `at("hit_ssd_durable") == at("hit_ram_durable") + 1`.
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
- **Chạm file:** `crates/emberkv-core/src/cstream.rs`, `io.rs`, `segtab.rs`, `sched.rs`, `shard.rs` (gồm `testkit::D0Rig`), `stats.rs`, `ops.rs` (danh sách bộ đếm trong test); `crates/emberkv-sim/tests/stage5_expire.rs` (file mới).
- **Hợp đồng:**

```rust
// io.rs
pub enum IoPurpose { /* như cũ */
    /// Lệnh đọc trọn 1 MiB một segment cache để thu hồi (hết hạn hoặc đẩy).
    CacheRead { seg: SegId, seg_seq: u64, reread: bool },
}

// segtab.rs
impl SegTab {
    /// Trả một segment SSD đã không còn ảnh về trạng thái `Free` (`ssd_free` tăng 1).
    /// `false`, không đổi gì, nếu là segment RAM, đã `Free`, hoặc vẫn còn `image`.
    pub(crate) fn free_ssd(&mut self, seg: SegId) -> bool;
}

// cstream.rs
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReclaimKind {
    Expired,
    #[allow(dead_code)] // T-5.4
    Evict,
}

#[derive(Debug)]
pub(crate) enum ReclaimPhase {
    /// Đang chờ `ReadDone` 1 MiB của `seg`. Bộ đệm chưa cấp ở đây.
    Reading,
    /// Đang duyệt `buf` (nằm ngoài `ram_segs`, mục 8.1) từ `next`, mỗi tick tối đa `TICK_BUDGET` bản ghi.
    Walking { buf: AlignedBuf, next: u32, visited: u32, left: BTreeSet<u32> },
    /// Đã duyệt hết (hoặc đã quét `remove_where` khi `swept = true`), chờ khoá của các offset trong `left` nhả.
    /// Giữ `buf` khi `swept = false` để xét lại đúng bản ghi (cần cho cả T-5.4).
    Draining { buf: Option<AlignedBuf>, left: BTreeSet<u32>, swept: bool },
}

#[derive(Debug)]
pub(crate) struct CacheReclaim {
    pub seg: SegId,
    pub seg_seq: u64,
    pub kind: ReclaimKind,
    pub reread: bool,
    /// Tổng byte đã chép lại trong lượt đẩy segment này (giữ qua lần đọc lại, dùng ở T-5.4).
    pub reinserted: u32,
    pub phase: ReclaimPhase,
}

pub struct CacheStreams { /* thêm trường */
    /// Tối đa một việc thu hồi segment cache đang chạy (một bộ đệm đọc ngoài ngân sách, mục 8.1).
    pub(crate) reclaim: Option<CacheReclaim>,
    /// Số lần phải dùng nhánh `remove_where` (để unit test khẳng định không quét oan).
    #[cfg(test)]
    pub(crate) sweeps: u64,
}

// cstream.rs (trên Shard)
impl Shard {
    /// Bước 3 của `tick` (`architecture.md` mục 15): thu hồi segment cache, tối đa `budget` bản ghi.
    pub(crate) fn cache_reclaim_tick(&mut self, budget: u32, now: Time, out: &mut Vec<Action>);
    /// `true` khi bước 3 còn việc đang làm trong RAM (`Walking`, `Draining`, hoặc còn segment tới hạn chờ đọc).
    pub(crate) fn cache_reclaim_pending(&self, now: Time) -> bool;
    /// Xử lý `ReadDone` của `CacheRead`.
    pub(crate) fn cache_read_done(&mut self, seg: SegId, seg_seq: u64, reread: bool,
                                  result: Result<AlignedBuf, IoError>, out: &mut Vec<Action>);
}
```

  - **Tích hợp vào `sched.rs` (`architecture.md` mục 15):**
    - `run_background` gọi theo đúng thứ tự: (1) `pump_commit(out)`; (2) `evict_tick(TICK_BUDGET, now, out)`; (3) `cache_reclaim_tick(TICK_BUDGET, now, out)`; (6) phát `WakeAt` sau `TICK_WAKE_NS` khi `self.eviction_pending() || self.cache_reclaim_pending(now)`.
    - Khi `reclaim` đang ở `ReclaimPhase::Reading` (đang chờ I/O từ đĩa), `cache_reclaim_pending` trả `false` để không đánh thức rỗng mỗi 1 ms; khi `ReadDone` về, `tick` kế chạy ngay. Khi `Walking` hoặc `Draining` (còn ô đang bị khoá), `cache_reclaim_pending` trả `true` nên `WakeAt` được phát (mục 15).
  - **Chọn segment hết hạn (`architecture.md` mục 11.2):**
    - Chỉ xét các segment nằm trong `cstreams.closed` (tức đã `Sealed`, `WriteDone` đã về, ảnh đã bị bỏ; segment trong `open` hoặc `writing` không bao giờ bị xét, nghiệm thu 3).
    - Bỏ qua mọi segment thuộc `Stream::C(7)` (nghiệm thu 2).
    - Chọn segment đầu tiên theo `seg_seq` tăng dần có `meta.max_expire != 0 && meta.max_expire <= now.wall_s`. Chạy ngay trong `tick` dù `ssd_free` đang cao hơn `LOW_WATER`.
    - Gỡ segment khỏi `cstreams.closed`, đặt `reclaim = Some(CacheReclaim { seg, seg_seq, kind: Expired, reread: false, reinserted: 0, phase: Reading })`, tăng `ssd_reads_bg += 1`, phát `Action::Read { io: io.alloc(CacheRead { seg, seg_seq, reread: false }), offset: ssd_offset(seg, 0), len: SEG_SIZE }`.
  - **Xử lý `cache_read_done` (`architecture.md` mục 7.4, 18):**
    1. Kiểm `reclaim` hiện tại khớp `(seg, seg_seq)`, đang ở `Reading`, và `segs.meta(seg)` có đúng `seg_seq`; sai thì bỏ qua.
    2. `result` là `Err(_)` hoặc `Ok(buf)` có `buf.len() != SEG_SIZE as usize`:
       - `reread == false`: đặt `reclaim.reread = true`, giữ `Reading`, tăng `read_retries += 1` và `ssd_reads_bg += 1`, phát lại đúng `Read` 1 MiB với `reread: true`.
       - `reread == true`: tăng `err_read` (nếu `Err`) hoặc `err_corrupt` (nếu sai độ dài), không bao giờ cả hai. Chạy `sweep_cache_segment(seg)` (dùng `index.remove_where` gỡ mọi ô có `slot.class() == Class::Cache && slot.addr().seg() == seg` mà khoá không bị giữ; ghi các offset còn bị khoá vào `left`). Nếu `left.is_empty()` thì gọi `finish_reclaim(out)` ngay; ngược lại sang `Draining { buf: None, left, swept: true }`.
    3. `result` là `Ok(mut buf)` đủ `SEG_SIZE` byte:
       - Đặt về 0 mọi byte của `buf` từ `meta.fill as usize` tới hết (`buf.as_mut_slice()[fill..].fill(0)`), loại bỏ hoàn toàn dữ liệu cũ của lần dùng trước khi segment đóng sớm và `Trim` không có tác dụng (nghiệm thu 7, `architecture.md` mục 7.4).
       - Chuyển sang `Walking { buf, next: SEG_HDR, visited: 0, left: BTreeSet::new() }`. Việc duyệt chạy ở `cache_reclaim_tick` (để tôn trọng `TICK_BUDGET` và thứ tự mục 15).
  - **Duyệt trong `cache_reclaim_tick` (`Walking` và `Draining`):**
    - **`Walking`:** trong khi `budget > 0`, gọi `walk_segment(buf.as_slice(), next, &crc, ...)` lấy từng bản ghi một (giống `ram.rs::next_record`):
      - Có bản ghi tại `offset` (kế tiếp là `next_off`): giảm `budget -= 1`, tăng `visited += 1`, đặt `next = next_off`. Giải mã bản ghi tại `offset`, tính `h`, `probe`, tra `candidates(probe)` tìm ô có `s.addr() == addr`:
        - Không thấy ô (bản ghi chết, đã bị đè/xoá/chép lên nóng, hoặc đã gỡ ở lượt đọc đầu trước khi đọc lại): bỏ qua.
        - Thấy ô và khoá `(bucket, tag, Class::Cache)` đang bị giữ: thêm `offset` vào `left`, **không** đụng tới ô (INV-24, nghiệm thu 6).
        - Thấy ô và khoá rỗi: với `Expired`, gọi `self.unlink(probe, addr)`.
      - `WalkStop::End` hoặc `WalkStop::Invalid { .. }`: xét `let bad = matches!(stop, WalkStop::Invalid { .. }) || visited != meta.rec_total;` (bắt cả trường hợp `total_len` bị lật thành 0 khiến `walk_segment` nhảy qua khối và dừng ở `End` với `visited < rec_total`, nghiệm thu 7):
        - `bad && !reclaim.reread`: bỏ `buf`, đặt `reclaim.reread = true`, `phase = Reading`, tăng `read_retries += 1`, `ssd_reads_bg += 1`, phát `Read` lại cả segment (`reread: true`). Lượt đọc mới sẽ duyệt lại từ `SEG_HDR` với `visited = 0`, `left` rỗng (`architecture.md` mục 7.4).
        - `bad && reclaim.reread`: tăng `err_corrupt += 1`, chạy `sweep_cache_segment(seg)` bằng `index.remove_where`. Rỗng `left` thì `finish_reclaim(out)`, ngược lại sang `Draining { buf: None, left, swept: true }`.
        - `!bad`: rỗng `left` thì `finish_reclaim(out)`, ngược lại sang `Draining { buf: Some(buf), left, swept: false }`.
    - **`Draining`:** duyệt các `offset` trong `left` (tối đa `budget` mục):
      - `swept == true`: dùng `remove_where` gỡ mọi ô `Class::Cache` có `s.addr() == addr` mà khoá rỗi; còn ô bị giữ thì để lại trong `left`, hết thì bỏ `offset` khỏi `left`.
      - `swept == false`: xét lại đúng bản ghi tại `offset` trong `buf` như ở `Walking`.
      - `left` rỗng thì gọi `finish_reclaim(out)`.
  - **Kết thúc (`finish_reclaim`):** gọi `segs.free_ssd(seg)`, tăng `segs_freed += 1`, tăng `cseg_freed_expired += 1` (với `Expired`), phát `Action::Trim { offset: ssd_offset(seg, 0), len: u64::from(SEG_SIZE) }`, đặt `cstreams.reclaim = None`. Không phát `Write` nào. Nếu còn segment hết hạn khác trong `closed`, phát ngay `Read` cho segment kế tiếp.
  - **Khoá theo key:** việc thu hồi **không bao giờ** giữ khoá; chỉ kiểm `locks.is_held` và bỏ qua bản ghi bị khoá. Nhờ vậy `GetCold` nhóm cache đang chờ `Read` trên key thuộc `seg` luôn thấy ô nguyên vẹn (INV-24) và `seg` không về `Free` trước khi `GetCold` nhả khoá.
  - **`D0Rig::take_actions` (`shard.rs`):** xử lý `Action::Trim { offset, len }` (gỡ dấu `submitted` và xoá khối trong `MemDisk`, ghi vào `others` để unit test kiểm được `Trim`).
  - **Bộ đếm thêm ở việc này (`architecture.md` mục 19):** `cseg_freed_expired` (sau `ram_to_ssd`). `ssd_reads_bg` đã có từ T-4.2 và tăng 1 cho mỗi `CacheRead` phát ra (kể cả lần đọc lại).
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
- **Chạm file:** `crates/emberkv-core/src/cstream.rs`, `segtab.rs`, `check.rs`, `stats.rs`, `ops.rs` (danh sách bộ đếm trong test); `crates/emberkv-sim/tests/stage5_evict.rs` (file mới).
- **Hợp đồng:**

```rust
// segtab.rs
impl SegTab {
    /// Tổng số segment SSD của kho.
    pub fn ssd_segs(&self) -> u32;
    /// `LOW_WATER` (`architecture.md` mục 7.2):
    /// `reserve_put() + max(LOW_WATER_MIN_SEGS, ssd_segs * LOW_WATER_PCT / 100)`.
    pub fn low_water(&self) -> u32;
}

// cstream.rs
/// Trần byte chép lại khi đẩy một segment cache: `SEG_SIZE * REINSERT_MAX_PCT / 100` (256 KiB).
pub(crate) const REINSERT_MAX_BYTES: u32 = SEG_SIZE * REINSERT_MAX_PCT / 100;

pub struct CacheStreams { /* thêm trường */
    /// Đang ở nhịp đẩy vì `ssd_free <= LOW_WATER`; tắt khi `ssd_free > LOW_WATER + LOW_WATER_SLACK`
    /// hoặc khi `closed` rỗng (`architecture.md` mục 11.3).
    pub(crate) evicting: bool,
}
```

  - **Vòng lặp trễ (hysteresis) trong `cache_reclaim_tick` (`architecture.md` mục 11.3):**
    1. Nếu `self.segs.ssd_free() <= self.segs.low_water()`: đặt `self.cstreams.evicting = true`.
    2. Nếu `self.segs.ssd_free() > self.segs.low_water().saturating_add(LOW_WATER_SLACK)`: đặt `self.cstreams.evicting = false`.
    3. Khi `reclaim` đang là `Some(_)`: đi tiếp `Walking` / `Draining` như T-5.3 (tối đa `budget` bản ghi).
    4. Khi `reclaim` là `None`, chọn nạn nhân kế tiếp theo thứ tự cố định:
       - Trước hết: segment hết hạn đầu tiên trong `closed` (C0..C6 có `max_expire != 0 && max_expire <= now.wall_s`) -> bắt đầu `ReclaimKind::Expired`. (Đúng bước 1 của mục 11.3: hết hạn luôn chạy trước đẩy.)
       - Không có segment hết hạn và `self.cstreams.evicting`: lấy phần tử đầu tiên của `closed` (`seg_seq` nhỏ nhất trong mọi dòng C0..C7, `BTreeMap::pop_first`) -> bắt đầu `ReclaimKind::Evict`. Nếu `closed` rỗng thì đặt `self.cstreams.evicting = false` (dừng, tránh đánh thức vô hạn khi SSD chứa toàn D0 hoặc segment C đang mở).
    - Số segment rỗi dùng ở bước 1–2 là `self.segs.ssd_free()`, không tính `PendingFree` (mục 11.3).
  - **Xử lý từng bản ghi sống (khoá rỗi) ở nhánh `ReclaimKind::Evict`:**
    1. Nếu `is_expired(rec.expire_at, now.wall_s)`: `self.unlink(probe, addr)`, xong.
    2. Bản ghi chỉ đủ điều kiện chép lại khi đủ ba điều kiện:
       - `slot.freq() >= 1`;
       - `cache_ttl_class(rec.expire_at, now.wall_s)` là `Some(target_class)` (hạn còn lại hiện tại `>= MIN_SSD_TTL` hoặc không có hạn; `target_class` có thể khác dòng cũ, nghiệm thu 3);
       - `reclaim.reinserted.saturating_add(rec.total_len) <= REINSERT_MAX_BYTES`.
    3. Không đủ điều kiện nào trong ba điều kiện trên: `self.unlink(probe, addr)`, xong. (Bản cũ của key đã được chép lên `RAM_HOT` ở T-5.2 có ô trỏ sang `RAM_HOT` nên bị coi là chết ngay từ bước tra ô và không tới đây, nghiệm thu 9.)
    4. Đủ cả ba: dựng `RecordSpec` với `epoch: self.epoch`, `expire_at: rec.expire_at`, `lsn: 0`, `class: Class::Cache`, `home: None`, và gọi `self.append_cache(target_class, &spec, now, out)` (nếu bộ đệm đích đầy thì đóng và ghi như T-5.2).
       - Trả `Some(new_addr)`: `index.replace(probe, addr, new_addr, span_of(new_addr.offset(), rec.total_len))`, `index.set_freq(probe, new_addr, slot.freq() - 1)`, `lower_live(seg)`, `raise_live(new_addr.seg())`, `reclaim.reinserted += rec.total_len`, `self.stats.cseg_reinsert_bytes += u64::from(rec.total_len)`. Không tăng `ram_to_ssd` (bộ đếm đó chỉ cho nhận từ RAM).
       - Trả `None` (dòng đích không cấp được segment vì `ssd_free <= RESERVE_PUT` hoặc `ram_free == 0`): `self.unlink(probe, addr)` (không ghi `ghost`, không tăng `ram_drop_no_space`).
  - **Đọc lại, khoá, lỗi đọc và kết thúc:** dùng chung hoàn toàn bộ máy của T-5.3 (`Reading` / `Walking` / `Draining` / đọc lại một lần / `remove_where` + `err_corrupt` hoặc `err_read` nếu vẫn thiếu sau lần đọc lại / bỏ qua bản ghi bị khoá rồi xét lại trong `Draining`). Trường `reclaim.reinserted` được giữ nguyên qua lần đọc lại, để tổng byte chép lại của cả segment không vượt `REINSERT_MAX_BYTES`. Khi `finish_reclaim` kết thúc nhánh `Evict`: `segs.free_ssd(seg)`, `segs_freed += 1`, `cseg_freed_evicted += 1`, phát `Trim` 1 MiB.
  - **Tương tác với D0 và mức dự trữ (`architecture.md` mục 7.2):** `SegTab::pick_ssd` đã đặt mức dự trữ của `Stream::C(_)` bằng `reserve_put()`, của `Stream::D0` bằng `reserve_clean()`, của `PUT` bền bằng `reserve_put()`, của `DELETE` bền bằng `reserve_delete()`. Vì `LOW_WATER > RESERVE_PUT > RESERVE_DELETE > RESERVE_CLEAN`, dòng C không bao giờ chạm phần dự trữ của nhóm bền; khi SSD đầy cache và một lệnh PUT bền tới, lệnh thành công ngay, rồi đẩy segment cache ở `tick` kế đưa `ssd_free` lên trên `LOW_WATER + LOW_WATER_SLACK`.
  - **`check.rs` (INV-16, nghiệm thu 6):** mở rộng `check_reserves`: ngoài phép kiểm `meta.free_at_alloc <= meta.reserve_at_alloc`, với mọi segment `Stream::C(_)` đang dùng không phải dựng lại lúc mở kho (`meta.free_at_alloc != NONE_U32`), kiểm thêm `meta.reserve_at_alloc < shard.segs.reserve_put()` (ở chặng 5, `reserve_put()` là hằng số trong suốt lần chạy; lỗi trả `INV-16: ...`). Nhờ vậy lỗi cấy hạ mức dự trữ của dòng C luôn bị bắt trực tiếp bằng `INV-16`.
  - **Bộ đếm thêm ở việc này (`architecture.md` mục 19):** `cseg_freed_evicted` (sau `cseg_freed_expired`), `cseg_reinsert_bytes` (sau `cseg_freed_evicted`).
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
- **Chạm file:** `crates/emberkv-sim/src/scenario.rs`, `workload.rs`, `runner.rs` (nếu bổ sung bộ đếm quan sát vào `RunStats`), `cli.rs` (nếu test dùng hằng mặc định); các test khẳng định `DEFAULT_SCENARIO` là `cold-read`: `crates/emberkv-sim/tests/stage2_check.rs`, `stage3_runner.rs`, `stage4_runner.rs`; `crates/emberkv-sim/tests/stage5_runner.rs` (file mới); `crates/emberkv-sim/mutants/T-5.5-a.patch` đến `T-5.5-d.patch` (file mới).
- **Hợp đồng:**

```rust
// scenario.rs
pub const DEFAULT_SCENARIO: &str = "cache-ssd";

pub struct Scenario { /* như cũ, thêm */
    /// Rút TTL đều theo sáu dải ứng với bảng lớp TTL trong `formats.md` mục 7.3
    /// (dưới 600 s, C0..C4 tới `ttl_max_s`), thay vì rút đều trên `[ttl_min_s, ttl_max_s]`.
    /// Các kịch bản cũ đặt `false` để không đổi dòng ngẫu nhiên và digest.
    pub ttl_spread: bool,
}
```

  - **Vì sao cần `ttl_spread`:** rút đều trên `1..=172 800` giây chỉ đưa 0,35% lệnh vào vùng `< 600` giây và 0,7% vào C0. Với `ttl_spread = true`, `Workload::put_op` chọn đều một trong sáu dải (`[1, 599]`, `[600, 1799]`, `[1800, 7199]`, `[7200, 28799]`, `[28800, 86399]`, `[86400, ttl_max_s]`) bằng số nguyên, rồi rút đều trong dải đó. Các kịch bản cũ giữ `ttl_spread = false` và không rút thêm số ngẫu nhiên nào.
  - **Tham số khởi đầu của `cache-ssd`** (điều chỉnh theo số đo từ test đo 100 seed ở `stage5_runner.rs`, ghi số đo vào chú thích như `durable-basic` và `cold-read`):

| Tham số | Giá trị khởi đầu |
|---|---|
| `ram_segs`, `ssd_segs`, `nbuckets` | 32, 64, `COLLIDE_NBUCKETS` |
| `steps`, `check_every` | 80 000, 256 |
| `durable_pct`, `get_pct`, `put_pct`, `delete_pct` | 3, 45, 45, 8 |
| value | 2 đến 8 KiB, 10% ngắn (`value_small_max = 512`) |
| key mỗi nhóm | 256 đến 2 048; `collide_tags = true` |
| TTL | `ttl_pct = 80`, `ttl_min_s = 1`, `ttl_max_s = 172_800` (2 ngày), `ttl_spread = true` |
| đồng hồ nhảy (chế độ thường) | `clock_jump = 1/1 000`, `clock_jump_max_s = 3 600` |
| `hot` (`HotMode`) | `seed_pct = 50`, `keys_min = 1 024`, `recent = 400`, `recent_pct = 70`, `clock_jump = 1/3 000`, `clock_jump_max_s = 600` |
| lỗi đọc | `read_flip = 1/20`, `read_err = 1/40`, `read_slow = 1/20`; chậm 1 đến 5 ms |
| `durable` (`DurableModes`) | `crashes_min = 1`, `crashes_max = 3`, `reopen_crash = 1/2`, `reopen_window = 40`, `straddle = 1/2`, `straddle_max = 2`, `double = 1/2`, `double_cmds = 1..=6`, `small_ssd_pct = 15`, `small_ssd_segs = 24`, `heavy_pct = 0`, `inflight_pct = 50`, `inflight_wait = 64` |
| `trim_noop`, `crash` | `1/2`, `Chance::NEVER` |

  - `small_ssd_pct = 15` (`small_ssd_segs = 24`) ép một phần seed đụng `RESERVE_PUT` (10) để phủ nhánh `ram_drop_no_space` và lỗi cấy `T-5.5-d`; 85% seed còn lại có 64 segment SSD, trong đó D0 chỉ dùng vài segment, giữ trên 16 segment cho các dòng C (`sim.md` mục 5).
  - **Test đo trong `stage5_runner.rs`:** chạy 100 seed `cache-ssd` và khẳng định phần lớn số seed có đủ: RAM quay vòng ít nhất 3 lần, `ram_to_ssd > 0`, `ram_drop_short_ttl > 0`, `ram_drop_cold > 0`, `hit_ssd_cache > 0`, `ssd_reads_bg > 0`, `read_retries > 0`, `cseg_freed_expired > 0`, `cseg_freed_evicted > 0`, `cseg_reinsert_bytes > 0`, có crash (và mọi key cache là `NOT_FOUND` sau crash, INV-4), và ở các seed 64 segment nhóm bền không lấn hết chỗ của dòng C. Mục tiêu tốc độ: dưới 2 giây mỗi seed ở bản release (`sim.md` mục 7).
  - **`DEFAULT_SCENARIO`:** đổi thành `"cache-ssd"` trong cùng commit, thêm `cache_ssd` vào `SCENARIOS`, cập nhật các test liệt kê ở "Chạm file".
  - **Lỗi cấy.** Ba dòng đầu của mỗi file: `# scenario: cache-ssd`, `# seeds: 1000`, và `# expect:` dưới đây.

| File | Sửa gì | `# expect:` |
|---|---|---|
| `T-5.5-a.patch` | `cstream.rs`: khi thu hồi segment hết hạn (`ReclaimKind::Expired`), trả segment (`finish_reclaim`) mà không gỡ ô của các bản ghi sống | `INV-7` |
| `T-5.5-b.patch` | `ops.rs`: trong `put_cache`, chỉ gỡ ô `Candidate::Cold` đầu tiên gặp trong chuỗi bucket thay vì gỡ tất cả | `INV-8, INV-3, INV-6` |
| `T-5.5-c.patch` | `cstream.rs`: khi đẩy segment cache (`ReclaimKind::Evict`), chép bản ghi sang segment mới (`append_cache`) nhưng không gọi `index.replace` và không gỡ ô cũ | `INV-7` |
| `T-5.5-d.patch` | `segtab.rs`: trong `pick_ssd`, cho `Stream::C(_)` dùng mức dự trữ `self.reserve_clean()` (hoặc `0`) thay cho `self.reserve_put()`, hoặc bỏ kiểm `ssd_free <= reserve` cho dòng C | `INV-16` |

  - Lỗi cấy không bị bắt trong 1 000 seed thì chỉnh tham số `cache-ssd`, không nới `# expect:`. Bị bắt bằng ID khác thì theo `sim.md` mục 10.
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
- **Chạm file:** `crates/emberkv-core/src/api.rs`, `cstream.rs`, `shard.rs` (cập nhật `ShardConfig` trong `testkit`); `crates/emberkv-uring/src/driver.rs`; `crates/emberkv-server/src/lib.rs`, `store.rs`, `tests/store.rs`; `crates/emberkv-bench/src/lib.rs`, file mới `crates/emberkv-bench/src/trace.rs`; `crates/emberkv-sim/src/scenario.rs` và các file `crates/emberkv-sim/tests/stage*.rs` khởi tạo trực tiếp `ShardConfig`; `scripts/bench.sh`.
- **Hợp đồng:**

```rust
// emberkv-core/src/api.rs
pub struct ShardConfig { /* như cũ, thêm */
    /// Tắt chia lớp TTL: mọi bản ghi cache được nhận xuống SSD đều vào C7 (`architecture.md` mục 17).
    /// Mặc định `false`.
    pub no_ttl_classes: bool,
}

// emberkv-uring/src/driver.rs
impl<M: Machine> Driver<M> {
    /// Nhân tốc độ tiến của `wall_s` đưa vào lõi thêm `scale` lần (`>= 1`) kể từ lúc khởi động;
    /// `mono_ns` giữ nguyên. Mặc định 1 (dùng `CLOCK_REALTIME` thô không đổi).
    pub fn with_wall_scale(self, scale: u32) -> Self;
}
/// Hàm thuần để unit test: khi `scale <= 1` trả nguyên `now`; khi `scale > 1` tính
/// `wall_s = start_wall_s.saturating_add(((now.mono_ns - start_mono_ns) as u128 * scale as u128 / 1_000_000_000) as u32)`.
pub(crate) fn scale_wall(now: Time, start_mono_ns: u64, start_wall_s: u32, scale: u32) -> Time;

// emberkv-server/src/lib.rs
pub struct RunArgs { /* như cũ, thêm */ pub wall_scale: u32 }
pub struct StoreArgs { /* như cũ, thêm */ pub wall_scale: u32, pub no_ttl_classes: bool }

// emberkv-bench/src/trace.rs
pub enum TraceOp { Get, Put { value_len: usize, ttl_s: u32 }, Delete }
pub struct TraceRecord { pub ts_s: u64, pub key: Vec<u8>, pub op: TraceOp }
pub enum ParsedLine { Record(TraceRecord), Skip }
/// Đọc một dòng CSV của Twitter cache-trace (`timestamp,key,key_size,value_size,client_id,op,ttl`).
pub fn parse_trace_line(line: &str) -> ParsedLine;

pub struct TraceCfg {
    pub host: String,
    pub port: u16,
    pub file: PathBuf,
    /// Hệ số tua nhanh theo cột thời điểm (`> 0.0`, mặc định `1.0`).
    pub speed: f64,
    /// Giới hạn thời gian ảo phát lại tính từ dòng đầu tiên (giây; mặc định 86 400 = 24 giờ; 0 = hết file).
    pub max_seconds: u64,
}
pub struct TraceSummary {
    pub total: u64,
    pub sent: u64,
    pub skipped: u64,
    pub err_full: u64,
}
pub fn replay_trace(cfg: &TraceCfg) -> Result<TraceSummary, BenchError>;
```

  - **`--no-ttl-classes` (`architecture.md` mục 17):**
    - `ShardConfig::no_ttl_classes` mặc định `false` ở mọi nơi khởi tạo cấu hình.
    - Trong `cstream.rs::cache_ttl_class`: vẫn kiểm `ttl_class(remaining)` để giữ nguyên ngưỡng `MIN_SSD_TTL` (bản ghi hạn dưới 600 giây vẫn bị bỏ với `ram_drop_short_ttl`). Khi `ttl_class` trả `Some(c)`, trả `Some(C_NO_EXPIRY)` nếu `self.cfg.no_ttl_classes` là `true`, ngược lại `Some(c)`. Trong `cstream.rs::append_cache`, nếu `class as usize == C_NO_EXPIRY` thì giữ `meta.max_expire = 0` (và T-5.3 vốn không bao giờ hết hạn nguyên segment C7), nên bật `--no-ttl-classes` đưa mọi bản ghi được nhận vào C7 và không có segment nào hết hạn nguyên khối.
    - `emberkv-server run --dir ...` nhận thêm `--no-ttl-classes` (cờ boolean, không đối số). `--ram-only` từ chối cờ này với mã 2 (`UsageError`).
  - **`--wall-scale <k>` (`architecture.md` mục 17, nghiệm thu 6):**
    - `emberkv-server run` (cả `--dir` lẫn `--ram-only`) nhận `--wall-scale <k>`, số nguyên `u32 >= 1` (mặc định 1; `0` hoặc không phải số là `UsageError`, mã 2).
    - `Driver` ghi nhớ `(start_mono_ns, start_wall_s)` từ `sys::now()` lúc khởi tạo và dùng `scale_wall` mỗi lần lấy `Time` đưa vào `Machine::handle` và `Machine::tick`. Dùng chênh lệch `mono_ns` (thay vì `wall_s` nguyên giây) để đồng hồ tiến mượt, tránh bậc thang 60 giây gây trượt test. Khi `scale == 1` trả nguyên `sys::now()`, nên hành vi lùi đồng hồ (`wall_floor`, T-4.6) không đổi.
    - Test trong `crates/emberkv-server/tests/store.rs`: khởi chạy `emberkv-server run --wall-scale 60` (trên kho tạm mới `format`), PUT một bản ghi cache với `ttl_s = 120`, ngủ 1 giây thật -> GET trả đúng value, ngủ thêm 2 giây thật (tổng 3 giây thật ≈ 180 giây kho) -> GET trả `NOT_FOUND`.
  - **Trình đọc và phát lại trace (`emberkv-bench trace`, nghiệm thu 1, 7, 8; luật R5 và R11):**
    - Dòng lệnh: `emberkv-bench trace --file <đường dẫn> --port <cổng> [--host <máy>] [--speed <k>] [--max-seconds <s>]`. Không thêm thư viện giải nén nào (R5); chỉ đọc file CSV đã giải nén bằng `BufReader<File>`.
    - **Kiểm định dạng cột trước khi code:** theo README của `github.com/twitter/cache-trace`, 7 cột phân tách bởi dấu phẩy là `timestamp,anonymized_key,key_size,value_size,client_id,operation,ttl`. Đối chiếu lại README trước khi viết mã; nếu thứ tự hoặc tên lệnh khác thì báo và chốt trước khi chạy đo.
    - Ánh xạ dòng:
      - `op` là `"get"` hoặc `"gets"` -> `TraceOp::Get`; `"set"` -> `TraceOp::Put { value_len, ttl_s }`; `"delete"` -> `TraceOp::Delete`. Mọi lệnh khác (`add`, `replace`, `cas`, `append`, `incr`, …), dòng thiếu/sai cột, `key` rỗng hoặc dài quá `KEY_MAX`, hoặc `Put` có `value_size > VAL_MAX` -> `ParsedLine::Skip` (tăng `skipped`).
      - Value của `Put` được tự sinh tất định đúng `value_len` byte (không dùng dữ liệu thật nào, luật R11).
      - `key` dùng đúng byte của cột `anonymized_key` (đã kiểm `1..=KEY_MAX`).
    - Nhịp phát lại (`--speed <k>`): gọi `t0` là `ts_s` của bản ghi đầu tiên gửi đi, `start = Instant::now()`. Trước khi gửi một bản ghi (hoặc một lô các bản ghi cùng `ts_s`, tối đa `TRACE_BATCH = 256` lệnh mỗi pipeline, dưới `CONN_PENDING_MAX`), nếu `ts_s - t0 >= max_seconds` (khi `max_seconds > 0`) thì dừng phát lại. Ngược lại tính đích `Duration::from_secs_f64((ts_s - t0) as f64 / speed)`; nếu chưa tới đích thì ngủ phần còn thiếu.
    - Phản hồi `ERR_FULL` trên PUT cache được đếm vào `err_full` và đi tiếp (không làm hỏng luồng pipeline); lỗi mạng hoặc mã lỗi bất thường (`ERR_CORRUPT`, `ERR_BAD_REQUEST`, …) làm dừng và trả `BenchError::Failed`.
    - Đầu ra của `emberkv-bench trace` (dạng `tên=giá trị`): `total=<n>`, `sent=<n>`, `skipped=<n>`, `skipped_pct=<p>`, `err_full=<n>`, với `skipped_pct = 100.0 * skipped / total` (0 nếu `total == 0`).
    - **Test tuân thủ luật R11:** toàn bộ unit test của `parse_trace_line` và test tích hợp của `replay_trace` dùng mẫu CSV vài dòng tự soạn ngay trong code test (không commit file trace tải về, không dữ liệu công ty nào).
  - **Đo H2 và H3 trong `scripts/bench.sh` (nghiệm thu 2, 3, 4, 5):**
    - Thêm hai lệnh con `scripts/bench.sh h2` và `scripts/bench.sh h3`, dùng chung hàm `bench_cache_trace` (mọi biến chỉnh được qua môi trường: `TRACE_FILE` bắt buộc trỏ tới file CSV công khai đã giải nén ngoài repo, `TRACE_SPEED` mặc định `60`, `TRACE_SECONDS` mặc định `86400`, `TRACE_RAM_GB`, `TRACE_SSD_GB`, `TRACE_MAX_KEYS`).
    - Mỗi lệnh chạy hai lượt độc lập trên hai thư mục kho tạm mới tạo dưới `target/` (không dùng lại kho đã chạy `--wall-scale`, vì `wall_floor` đã vượt đồng hồ thật):
      1. `ttl_classes=on`: chạy `emberkv-server run --dir <tmp> --port <p> --ram-gb ... --wall-scale "$TRACE_SPEED"`.
      2. `ttl_classes=off`: thêm cờ `--no-ttl-classes`.
    - Ở mỗi lượt: chờ `Ready` bằng `emberkv-bench stats`, chụp `STATS` đầu (`before`), chạy `emberkv-bench trace --file "$TRACE_FILE" --port <p> --speed "$TRACE_SPEED" --max-seconds "$TRACE_SECONDS"`, chụp `STATS` cuối (`after`), rồi tính hiệu số `Δ = after - before`:
      - `H2 = Δssd_bytes_c / Δclient_bytes_cache` (thoát khác 0 nếu `Δclient_bytes_cache == 0`).
      - `H3 = 100 * Δcseg_freed_expired / (Δcseg_freed_expired + Δcseg_freed_evicted)` (nếu mẫu số bằng 0 thì in `H3=N/A (no cache segments freed)` và thoát khác 0 với `h3`).
    - In đầy đủ hai lượt (`ttl_classes=on` và `ttl_classes=off`), các hiệu số gốc (`Δssd_bytes_c`, `Δclient_bytes_cache`, `Δcseg_freed_expired`, `Δcseg_freed_evicted`, `Δerr_corrupt`, `Δerr_read`), `skipped_pct`, `k`, cỡ RAM, cỡ SSD, và môi trường (Linux trực tiếp hay WSL2). Script chỉ in số, không tự so với ngưỡng (`process/PROCESS.md` mục 3).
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
