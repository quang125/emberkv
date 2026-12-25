# Chặng 2: Shard RAM cho nhóm cache

Trạng thái spec: ĐÃ DUYỆT

## Mục tiêu

Có một server cache thuần RAM chạy được qua mạng: GET, PUT, DELETE, TTL, tự đẩy dữ liệu nguội khi đầy. Chưa có SSD, chưa có nhóm bền. Mọi cấu trúc dữ liệu trong RAM mà các chặng sau cần (bản ghi, chỉ mục, segment, vùng mới, vùng nóng) được dựng ở đây.

## Phạm vi

- Làm: module `record`, `index`, `segtab` (phần RAM), `ram`, `ops` (nhóm cache), `sched`, `stats`, `check`, `shard` của `emberkv-core`; `emberkv-proto`; phần mạng của `emberkv-uring` và module `sys` của nó; `emberkv-server run --ram-only`; `emberkv-client` một shard; `emberkv-bench` tối thiểu; kịch bản `cache-ram`; `scripts/mutants.sh`.
- Không làm: file, D0, nhóm bền, đọc nguội, nhiều shard. Lệnh nhóm bền nhận `ERR_BAD_REQUEST`.

Cấu hình của chặng này luôn có `ram_only = true`. Các dòng "kho có SSD" và dòng bản sao nóng trong hai bảng ở `architecture.md` mục 8.3 và 8.4 chưa áp dụng. `epoch` của mọi bản ghi và mọi phần đầu segment ở chặng này là 0.

## Việc

Mười một việc, làm theo số thứ tự. Quy ước chung của chặng này:

- Mọi kiểu và hàm nêu trong "Hợp đồng" là `pub`. Kiểu dữ liệu thuần (struct và enum chỉ mang giá trị) có `Debug`, `Clone`, `PartialEq`; enum không mang dữ liệu có thêm `Copy`, `Eq`.
- Unit test nằm trong chính file nguồn của việc. Test phải chạy lõi qua nhiều sự kiện thì dùng `Harness` và nằm ở `crates/emberkv-sim/tests/`. Test tích hợp của các crate khác nằm ở thư mục `tests/` của crate đó.
- Tiêu chí viết dưới dạng một lệnh (`emberkv-sim …`, `scripts/…`) được chạy đúng bằng lệnh đó. Dòng cuối của lệnh được dán vào báo cáo việc.

### T-2.1 Bản ghi và segment

- **Mục tiêu:** Mã hoá, giải mã và kiểm bản ghi và phần đầu segment; duyệt một segment.
- **Đọc trước:** `formats.md` mục 6, 7.1, 7.2, 7.4.
- **Chạm file:** `crates/emberkv-core/src/record.rs`.
- **Hợp đồng:**

```rust
pub struct RecordRef<'a> { pub lsn: Lsn, pub epoch: u32, pub expire_at: u32, pub class: Class, pub tombstone: bool,
                           pub home: Option<Addr>, pub key: &'a [u8], pub value: &'a [u8], pub total_len: u32 }
pub struct RecordSpec<'a> { pub lsn: Lsn, pub epoch: u32, pub expire_at: u32, pub class: Class, pub tombstone: bool,
                            pub home: Option<Addr>, pub key: &'a [u8], pub value: &'a [u8] }
pub enum RecordError { TooShort, BadLength, BadVersion, BadReserved, BadLimits, BadCrc, BadMagic }

pub fn encoded_len(key_len: usize, val_len: usize, hot_copy: bool) -> u32;
pub struct RecordCrc { /* trạng thái CRC sau store_id, tính một lần cho mỗi kho */ }                   // D-24
impl RecordCrc { pub fn new(store_id: u64) -> RecordCrc; }                                             // D-24
pub fn encode(spec: &RecordSpec, crc: &RecordCrc, out: &mut [u8]) -> u32; // trả total_len; out phải đủ dài
pub fn decode<'a>(buf: &'a [u8], max_len: u32, crc: &RecordCrc) -> Result<RecordRef<'a>, RecordError>;
pub fn set_home(buf: &mut [u8], home: Addr, crc: &RecordCrc);             // sửa home và tính lại crc

pub struct SegHeader { pub stream: Stream, pub seg_id: SegId, pub created_s: u32, pub seg_seq: u64,
                       pub first_lsn: Lsn, pub next_seg: Option<SegId>, pub epoch: u32, pub store_id: u64,
                       pub chain_seq: u64 }
pub fn encode_seg_header(h: &SegHeader, out: &mut [u8]);
pub fn decode_seg_header(buf: &[u8]) -> Result<SegHeader, RecordError>;

pub enum WalkStop { End, Stopped { offset: u32 }, Invalid { offset: u32, err: RecordError } }
pub fn walk_segment<'a>(seg: &'a [u8], from: u32, crc: &RecordCrc, f: impl FnMut(u32, RecordRef<'a>) -> bool) -> WalkStop;
```

  - `epoch` là epoch của lần chạy đã ghi bản ghi (`formats.md` mục 6). `home` có giá trị thì bản ghi là bản sao nóng.
  - `encode`: `out` ngắn hơn `total_len` là lỗi lập trình (hoảng loạn). Phần đệm là byte 0.
  - `decode(buf, max_len)`: `max_len` là số byte từ đầu bản ghi tới cuối segment. Các phép kiểm theo `formats.md` mục 6, xét theo thứ tự sau: `buf` ngắn hơn 40 byte là `TooShort`; `total_len` không là bội của 8, nhỏ hơn 40, hoặc vượt `max_len` là `BadLength`; `buf` ngắn hơn `total_len` là `TooShort`; `ver` khác 1 là `BadVersion`; bit dự trữ của `flags` khác 0 là `BadReserved`; `key_len` hoặc `val_len` ngoài giới hạn, hoặc `total_len` không khớp công thức, là `BadLimits`; sai `crc` là `BadCrc`.
  - `decode_seg_header` theo điều kiện hợp lệ ở `formats.md` mục 7.1: `buf` ngắn hơn 64 byte là `TooShort`; sai `magic` là `BadMagic`; `ver` khác 1 là `BadVersion`; `flags` hoặc phần dự trữ khác 0 là `BadReserved`; mã `stream` không có ở mục 7.2 là `BadLimits`; sai `crc` là `BadCrc`. `next_seg` bằng `NONE_U32` trên đĩa là `None`.
  - `walk_segment` duyệt theo `formats.md` mục 7.4, bắt đầu ở `from`. Hàm `f` nhận offset và bản ghi, trả `true` để đi tiếp, `false` để dừng. Khi `f` trả `false`, kết quả là `WalkStop::Stopped { offset }`, với `offset` là vị trí của bản ghi kế tiếp chưa thăm, để việc nền chạy tiếp ở `tick` sau. Hết segment là `End`. Gặp bản ghi không hợp lệ là `Invalid` kèm vị trí của nó.
  - `BadMagic` còn được dùng cho superblock ở chặng 3.
- **Nghiệm thu:**
  1. Mã hoá rồi giải mã cho lại đúng mọi trường, gồm `epoch`, với key 1 và 255 byte, value 0 và 8192 byte, có và không có `home`.
  2. Một mẫu byte cố định viết tay trong test giải mã ra đúng giá trị mong đợi (khoá định dạng). Một mẫu thứ hai cho phần đầu segment, có `epoch` và `chain_seq` khác 0.
  3. Lật từng bit một của một bản ghi hợp lệ: `decode` không bao giờ trả `Ok` với nội dung khác bản gốc, và không bao giờ hoảng loạn.
  4. `decode` trên 100 000 bộ đệm ngẫu nhiên không hoảng loạn.
  5. `walk_segment` trả đúng số bản ghi; nhảy qua vùng byte 0 tới khối kế tiếp đúng quy tắc 7.4; dừng với `Invalid` ở bản ghi hỏng đầu tiên.
  6. `set_home` cho bản ghi vẫn hợp lệ với `home` mới.
  7. `decode` với `max_len` nhỏ hơn `total_len` của một bản ghi hợp lệ trả `BadLength`.
  8. Mã hoá rồi giải mã phần đầu segment cho lại đúng mọi trường. Sai `magic` trả `BadMagic`. Lật từng bit một của một phần đầu hợp lệ: `decode_seg_header` không bao giờ trả `Ok` với nội dung khác bản gốc.
  9. `walk_segment` với `f` trả `false` ở bản ghi thứ hai: `f` được gọi đúng hai lần, và kết quả là `Stopped` với `offset` của bản ghi thứ ba. Gọi lại từ `offset` đó thì thăm đúng các bản ghi còn lại.
- **Bất biến liên quan:** INV-7.
- **Review:** bắt buộc.
- **Phụ thuộc:** chặng 1.

### T-2.2 Chỉ mục

- **Mục tiêu:** Bảng chính cỡ cố định, vùng tràn, và bảy thao tác.
- **Đọc trước:** `formats.md` mục 4, 5, 9.2 (loại 1 và 2); `architecture.md` mục 6.1.
- **Chạm file:** `crates/emberkv-core/src/index.rs`.
- **Hợp đồng:** `Probe` và bảy thao tác ở `architecture.md` mục 6.1 (`candidates`, `insert`, `replace`, `remove`, `bump_freq`, `set_freq`, `remove_where`), đúng chữ ký ở đó, tất cả là `pub` và là hàm của `Index`. Thao tác thứ bảy và các hàm còn lại của `Index`:

```rust
pub struct Index { /* riêng tư */ }
impl Index {
    pub fn new(nbuckets: u32) -> Index;
    pub fn remove_where(&mut self, f: impl FnMut(u32, Slot) -> bool) -> u64;
    pub fn used_slots(&self) -> u64;
    pub fn overflow_buckets(&self) -> u32;
    pub fn memory_bytes(&self) -> u64;                       // bảng chính + vùng tràn
    pub fn for_each_slot(&self, f: impl FnMut(u32 /*bucket chính*/, Slot));
    pub fn export_page(&self, page: u32, primary: &mut [u64; 512], overflow: &mut Vec<u64>);
    pub fn import_page(&mut self, page: u32, primary: &[u64; 512], overflow: &[u64]);
}
```

  - `candidates` trả ô theo thứ tự duyệt ở `formats.md` mục 5. Kiểu trả về là `Candidates`: kiểu tự viết (không thêm thư viện), giữ 8 ô trên ngăn xếp và tràn sang `Vec`; có `len`, `is_empty`, `iter`. `iter` cho ra các `Slot` theo đúng thứ tự duyệt.
  - `remove_where`: đối số đầu của `f` là số bucket chính. Hàm gỡ mọi ô mà `f` trả `true` và trả số ô đã gỡ. Bucket tràn trở nên rỗng được gỡ khỏi chuỗi như ở `remove`. Nơi dùng đến sau: gỡ mọi ô nhóm cache khi khôi phục (chặng 3), và quét chỉ mục khi một segment cache có bản ghi hỏng (chặng 5).
  - Bucket tràn nằm trong danh sách rỗi luôn toàn byte 0, kể cả word 7. Danh sách rỗi được giữ bằng một cấu trúc riêng, không xâu qua word 7.
  - `for_each_slot` thăm mọi ô khác rỗng, kèm số bucket chính của chuỗi chứa nó.
  - `export_page` và `import_page` phục vụ checkpoint; nơi dùng là T-6.2. Việc này khai báo, hiện thực và kiểm cả hai. Trang `page` gồm bucket chính `64 × page` đến `64 × page + 63`; bảng chính có `ceil(nbuckets / 64)` trang.
    - `export_page` chép 512 word của trang vào `primary`, trong đó word 7 của mỗi bucket được ghi bằng số ô tràn của chuỗi bucket đó (0 nếu không có). Phần bucket còn thiếu ở trang cuối là word 0. Rồi nó nối vào `overflow` các ô tràn khác rỗng của 64 chuỗi, xếp theo số bucket tăng dần rồi theo thứ tự duyệt của chuỗi.
    - `import_page` làm ngược lại trên một chỉ mục vừa tạo: bucket chính lấy từ `primary` (word 7 đặt lại bằng 0), rồi các ô tràn được chèn lại vào bucket tràn mới cấp, nối vào đúng chuỗi theo số đếm ở word 7. Ô bằng 0 trong `overflow` vẫn được tính vào số đếm của chuỗi nhưng bị bỏ qua khi chèn.
- **Nghiệm thu:**
  1. Chèn rồi tra thấy; `replace` đổi đúng ô có địa chỉ cũ; `remove` làm ô biến mất.
  2. Chèn 8 key cùng bucket: ô thứ tám nằm ở bucket tràn; tra vẫn thấy cả tám.
  3. Gỡ hết ô của một bucket tràn: bucket đó được gỡ khỏi chuỗi, toàn byte 0 (kể cả word 7) khi nằm trong danh sách rỗi, và được dùng lại ở lần tràn sau.
  4. Hai ô cùng tag cùng nhóm trong một chuỗi: `candidates` trả cả hai, đúng thứ tự. Chín ô cùng tag cùng nhóm trong một chuỗi: `candidates` trả đủ chín, đúng thứ tự.
  5. Ô cùng tag khác nhóm không xuất hiện trong `candidates`.
  6. So với một mô hình `BTreeMap` qua 1 000 000 thao tác ngẫu nhiên, gồm cả `remove_where`: nội dung luôn khớp.
  7. Với `nbuckets = ceil(max_keys / 7)` và `max_keys = 1 000 000`, nạp đủ `max_keys` key có băm ngẫu nhiên: `memory_bytes / used_slots <= 13.0`.
  8. `remove_where` gỡ đúng các ô mà `f` trả `true`, trả đúng số ô đã gỡ, và gỡ khỏi chuỗi mọi bucket tràn trở nên rỗng.
  9. Dựng một chỉ mục có chuỗi tràn dài tới ba bucket và `nbuckets` không phải bội của 64. Gọi `export_page` cho mọi trang rồi `import_page` vào một `Index::new` cùng `nbuckets`: `candidates` của mọi `Probe` trả cùng dãy ô như chỉ mục gốc, và `used_slots` bằng nhau. Word 7 của mỗi bucket trong `primary` bằng số ô tràn của chuỗi đó.
  10. Đặt một ô trong `overflow` về 0 trước khi `import_page`: ô đó không có trong chỉ mục mới, các ô còn lại vẫn về đúng chuỗi của mình.
- **Bất biến liên quan:** INV-7, INV-8.
- **Review:** bắt buộc.
- **Phụ thuộc:** chặng 1.

### T-2.3 Bảng segment và kho segment RAM

- **Mục tiêu:** Cấp, giữ và trả segment chỉ nằm trong RAM; hai hàng FIFO.
- **Đọc trước:** `architecture.md` mục 7.1, 7.3, 8.1; `formats.md` mục 7.1, 7.4.
- **Chạm file:** `crates/emberkv-core/src/segtab.rs`.
- **Hợp đồng:**

```rust
pub struct SegTab { /* riêng tư */ }
impl SegTab {
    pub fn new(ram_segs: u32, ssd_segs: u32, store_id: u64) -> SegTab;         // chặng 2 gọi với (ram_segs, 0, 0)
    pub fn alloc_ram(&mut self, stream: Stream, now: Time) -> Option<SegId>;   // mã nhỏ nhất còn rỗi; có sẵn phần đầu segment
    pub fn free_ram(&mut self, seg: SegId);
    pub fn meta(&self, seg: SegId) -> Option<&SegMeta>;
    pub fn meta_mut(&mut self, seg: SegId) -> Option<&mut SegMeta>;
    pub fn append(&mut self, seg: SegId, spec: &RecordSpec) -> Option<Addr>;   // None nếu không đủ chỗ
    pub fn read(&self, addr: Addr) -> Option<Result<RecordRef<'_>, RecordError>>;   // None nếu segment không có ảnh
    pub fn seal(&mut self, seg: SegId);
    pub fn ram_free(&self) -> u32;
    pub fn ram_used(&self) -> u32;
}

pub struct Fifo { /* riêng tư */ }     // hàng các SegId đã đóng, vào trước ra trước
impl Fifo {
    pub fn new() -> Fifo;
    pub fn push_back(&mut self, seg: SegId);
    pub fn pop_front(&mut self) -> Option<SegId>;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
}
```

  - `SegMeta`, `SegState`, `SegImage` đúng như `architecture.md` mục 7.1, mọi trường là `pub`. `SegState` mang mã số `Free = 0, Reserved = 1, Open = 2, Sealed = 3, PendingFree = 4`. Việc này tạo `SegMeta` với đủ mọi trường, kể cả những trường chặng sau mới dùng (`flushed`, `durable`, `first_lsn`, `last_lsn`, `bad`, `free_at_alloc`, `reserve_at_alloc`). Segment RAM có `bad = false`, `free_at_alloc = NONE_U32`, `reserve_at_alloc = 0`.
  - `alloc_ram` nhận `Stream::RamNew` hoặc `Stream::RamHot`. Mã của segment RAM là `RAM_SEG_BASE` cộng chỉ số; luôn lấy mã nhỏ nhất còn rỗi. Segment mới ở trạng thái `Open`, có ảnh `Mutable` và `fill = 64`.
  - Ảnh của một segment được xoá trắng mỗi lần cấp, kể cả khi dùng lại bộ đệm cũ. Quy tắc duyệt ở `formats.md` mục 7.4 dựa vào điều này.
  - Phần đầu của segment RAM: `seg_seq` là số kế tiếp của shard (bắt đầu từ 1), `first_lsn = 0`, `next_seg = NONE_U32`, `chain_seq = 0`, `epoch` hiện tại (0 ở chặng 2), `store_id` đã cho, `created_s = now.wall_s`. `SegTab` giữ bộ đếm `seg_seq`, dùng chung cho mọi dòng ghi, và giữ `epoch` hiện tại.
  - `append` nối bản ghi tại `fill` của ảnh `Mutable`, rồi cập nhật `fill`, `rec_total` và `max_expire`. `read` giải mã bản ghi tại `addr` từ ảnh. `seal` chuyển segment sang `Sealed`. `free_ram` trả segment và bỏ ảnh.
  - `ram_used` đếm theo `architecture.md` mục 8.1; ở chặng này đó là số segment RAM đang được cấp. `ram_free` bằng `ram_segs` trừ `ram_used`.
- **Nghiệm thu:**
  1. Cấp `ram_segs` segment thì lần cấp kế tiếp trả `None`; trả một cái thì cấp lại được đúng mã đó.
  2. `append` trả địa chỉ tăng dần, bội của 8; khi không đủ chỗ trả `None` và không đổi `fill`.
  3. `read` trả đúng bản ghi vừa nối; với địa chỉ của segment đã trả thì trả `None`.
  4. Mọi segment vừa cấp có phần đầu hợp lệ theo `decode_seg_header`: `seg_seq` tăng 1 qua mỗi lần cấp kể từ 1, `first_lsn = 0`, `next_seg` là `None`, `chain_seq = 0`, `epoch = 0`, `store_id` bằng giá trị đã truyền cho `new`, `created_s = now.wall_s`.
  5. `rec_total` tăng đúng theo số lần nối.
  6. Cấp một segment, nối vài bản ghi, trả nó, rồi cấp lại: ảnh mới toàn byte 0 từ offset 64, và `walk_segment` trên ảnh đó trả `End` mà không thăm bản ghi nào.
  7. `SegMeta` của một segment RAM vừa cấp có `bad = false`, `free_at_alloc = NONE_U32`, `reserve_at_alloc = 0`.
  8. `Fifo` trả các mã theo đúng thứ tự đưa vào; `is_empty` đúng khi và chỉ khi `len` bằng 0.
- **Bất biến liên quan:** INV-15.
- **Review:** không cần.
- **Phụ thuộc:** T-2.1.

### T-2.4 GET, PUT, DELETE cho nhóm cache

- **Mục tiêu:** Ba lệnh chạy hoàn toàn trong RAM, đúng quy tắc trùng tag và hết hạn.
- **Đọc trước:** `architecture.md` mục 4.1, 4.2, 6.2, 6.3, 8.2, 9.1 (bước 1 đến 3), 9.2, 9.4, 18, 19; `protocol.md` mục 3; `sim.md` mục 6.7.
- **Chạm file:** `crates/emberkv-core/src/ops.rs`, `crates/emberkv-core/src/stats.rs`, `crates/emberkv-core/src/shard.rs`.
- **Hợp đồng:**
  - `Shard` có các hàm ở `architecture.md` mục 4.1 và hiện thực `Machine`, gồm cả `phase`. `Shard::open` dựng `Index::new(cfg.nbuckets)` và `SegTab::new(cfg.ram_segs, 0, 0)`; băm dùng `cfg.hash_seed`. `check_invariants` trả `Ok(())` cho tới T-2.6.
  - `Shard::open` với `ram_only = true` sang `Ready` ngay, không phát hành động nào. `ram_segs` nhỏ hơn `RAM_SEGS_MIN` thì `open` phát `Fatal`.
  - Thứ tự kiểm của mọi lệnh: giới hạn độ dài (key rỗng nhận `ERR_BAD_REQUEST`; key dài hơn `KEY_MAX` hoặc value dài hơn `VAL_MAX` nhận `ERR_TOO_LARGE`), nhóm (`Durable` nhận `ERR_BAD_REQUEST` ở chặng này), shard (`ERR_WRONG_SHARD` nếu `nshards > 1` và sai), rồi mới xử lý.
  - Thời gian: mọi phép so hạn dùng `wall = max(now.wall_s, wall_floor)` (`architecture.md` mục 4.1). Ở shard thuần RAM, `wall_floor` bắt đầu từ 0 và tăng theo `wall` lớn nhất từng thấy.
  - `expire_at = wall + ttl_s` nếu `ttl_s > 0`, dùng phép cộng bão hoà; ngược lại 0. `wall` ở đây là thời gian của kho lúc request tới shard, không phải lúc lệnh được chạy lại sau khi xếp hàng sau một khoá.
  - So key là so cả byte của key lẫn bit nhóm của bản ghi với nhóm của ô (`architecture.md` mục 6.2).
  - Ứng viên mà `SegTab::read` trả `None` hoặc `Err` ở shard thuần RAM là lỗi của kho, và không được làm hoảng loạn: lõi bỏ qua ứng viên đó, và `check_invariants` là nơi báo lỗi (INV-7).
  - PUT đè một key đang có trong RAM: sau khi thay ô, `freq` của ô được đặt theo `architecture.md` mục 8.2 (0, hoặc 1 nếu trúng bộ lọc "vừa bị bỏ").
  - Ở việc này chưa có việc đẩy (T-2.5): không còn segment RAM rỗi thì PUT nhận `ERR_FULL`.
  - Bảng khoá theo key (`BTreeMap<u64, VecDeque<OpId>>`) và kiểu `OpId` (chỉ số 32 bit cộng số thế hệ 32 bit) đã có mặt với đúng cấu trúc ở `architecture.md` mục 6.3, dù ở chặng này không thao tác nào giữ khoá. Bảng thao tác đang chờ (`architecture.md` mục 9.5) thuộc T-3.3.
  - `Stats` là struct có các trường `pub u64`. Việc này tạo mọi trường ghi "Từ chặng 2" trong bảng ở `architecture.md` mục 19, đúng tên và đúng thứ tự bảng. `Op::Stats` trả mỗi trường một dòng `tên=giá trị`, theo thứ tự đó.
  - `Event::Shutdown`: sang `Draining`; request mới nhận `ERR_SHUTTING_DOWN`; ở chặng 2 không có thao tác chờ nên phát `Action::Stopped` ngay trong lần `handle` đó; sau đó bỏ qua mọi sự kiện. `ConnClosed`: không làm gì. `ReadDone`, `WriteDone`, `SyncDone` ở chặng 2: bỏ qua.
- **Nghiệm thu:**
  1. PUT rồi GET trả đúng value. PUT hai lần rồi GET trả bản sau.
  2. DELETE rồi GET trả `NOT_FOUND`. DELETE key không tồn tại trả `OK`.
  3. PUT với `ttl_s = 10`; GET khi `wall_s` tăng 9 trả value; tăng 10 trả `NOT_FOUND`, và ô đã bị gỡ.
  4. Hai key khác nhau được ép cùng bucket và cùng tag (chọn seed và key trong test): cả hai GET đều đúng; PUT lại một key không làm mất key kia.
  5. Cùng chuỗi key ở nhóm cache và nhóm bền: lệnh nhóm bền nhận `ERR_BAD_REQUEST`, không ảnh hưởng key nhóm cache.
  6. Key 0 byte nhận `ERR_BAD_REQUEST`. Key `KEY_MAX + 1` byte và value `VAL_MAX + 1` byte nhận `ERR_TOO_LARGE`.
  7. Mỗi `Request` cho đúng một `Reply`.
  8. Sau một chuỗi PUT đè cùng key, `rec_live` của các segment cũ giảm tương ứng.
  9. `STATS` có đủ các tên của chặng 2 trong bảng ở `architecture.md` mục 19, theo đúng thứ tự bảng. Sau một PUT, một GET trúng và một GET trượt: `put_cache`, `hit_ram_cache`, `miss_cache` mỗi cái bằng 1 và `get_cache` bằng 2.
  10. `Shutdown`: lần `handle` đó phát đúng một `Action::Stopped`; `phase()` trả `Stopped`; `Request` tới sau đó không sinh hành động nào.
  11. `ConnClosed`, `ReadDone`, `WriteDone`, `SyncDone` không sinh hành động nào và không đổi trạng thái của shard.
  12. `Shard::open` với `ram_segs = RAM_SEGS_MIN - 1` phát `Fatal`. Với `ram_segs = RAM_SEGS_MIN` thì `phase()` trả `Ready` và không có hành động nào.
  13. PUT với `ttl_s = 10` lúc `wall_s = 1000`; một request khác tới lúc `wall_s = 1011`; rồi đồng hồ lùi về 1005 và GET key đó: trả `NOT_FOUND`.
  14. PUT một key, GET nó ba lần, rồi PUT đè: `freq` của ô mới bằng 0.
- **Bất biến liên quan:** INV-2, INV-3, INV-5, INV-8, INV-22, INV-23.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-2.2, T-2.3.

### T-2.5 Đẩy khỏi RAM và lịch việc nền

- **Mục tiêu:** Khi RAM đầy, bản ghi nguội bị bỏ, bản ghi nóng ở lại.
- **Đọc trước:** `architecture.md` mục 6.3 (đoạn "Việc nền và khoá"), 8, 15, 19; `formats.md` mục 7.4.
- **Chạm file:** `crates/emberkv-core/src/ram.rs`, `crates/emberkv-core/src/sched.rs`, `crates/emberkv-core/src/ops.rs`, `crates/emberkv-core/src/shard.rs`.
- **Hợp đồng:**
  - Vùng mới và vùng nóng là hai `Fifo`. Hạn mức vùng mới là `max(1, ram_segs × NEW_AREA_PCT / 100)` (chia nguyên); vùng nóng nhận phần còn lại.
  - Việc đẩy chạy khi số segment RAM rỗi dưới `RAM_FREE_MIN`: lấy đầu hàng của vùng mới nếu vùng mới vượt hạn mức, ngược lại lấy đầu hàng của vùng nóng. Hàng được chọn mà rỗng thì lấy hàng kia.
  - Đẩy segment `RAM_NEW` theo bảng ở `architecture.md` mục 8.3 (bỏ dòng "kho có SSD"). Đẩy segment `RAM_HOT` theo bảng ở mục 8.4 (bỏ dòng bản sao nóng và dòng "kho có SSD").
  - Dòng đầu của cả hai bảng phải có mặt, dù ở chặng này chưa thao tác nào giữ khoá: bản ghi còn sống mà khoá của nó đang bị giữ thì để lại; segment chưa được giải phóng và được xét lại ở `tick` sau.
  - Không cấp được segment `RAM_HOT` để chép thì bản ghi được xử lý như có `freq = 0`.
  - Việc đẩy chạy trong `tick`, mỗi lần tối đa `TICK_BUDGET` bản ghi, và ghi nhớ vị trí đang duyệt giữa các lần (`WalkStop::Stopped`).
  - Đẩy khẩn: khi PUT không cấp được segment, đẩy trọn một segment ngay trong `handle`, rồi thử lại một lần. Nếu việc đẩy theo `tick` đang dở một segment thì đẩy khẩn làm tiếp chính segment đó tới hết rồi mới xét segment kế trong hàng. Segment còn bản ghi bị khoá thì bỏ qua, thử segment kế trong hàng. Không giải phóng được segment nào, hoặc thử lại vẫn không cấp được, thì lệnh nhận `ERR_FULL`.
  - Bộ lọc "vừa bị bỏ" theo `architecture.md` mục 8.5.
  - `tick` phát `WakeAt` tại `now.mono_ns + TICK_WAKE_NS` khi còn việc đẩy dang dở.
  - Việc này tăng các bộ đếm `ram_drop_cold`, `ram_drop_expired`, `ram_to_hot`, theo nghĩa ở bảng của `architecture.md` mục 19.
- **Nghiệm thu:**
  1. Ghi lượng dữ liệu gấp 10 lần RAM, không đọc gì: không lần PUT nào nhận `ERR_FULL`; số segment RAM đang dùng không bao giờ vượt `ram_segs`.
  2. Một key được GET đều đặn trong lúc ghi tràn RAM: key đó vẫn GET được ở cuối.
  3. Một key không bao giờ được đọc: sau khi ghi tràn RAM, GET trả `NOT_FOUND`.
  4. Một key bị bỏ rồi được PUT lại ngay: bản ghi mới có `freq = 1` (bộ lọc trúng).
  5. Bản ghi hết hạn nằm trong segment bị đẩy: ô bị gỡ, không được chép đi đâu.
  6. Bản ghi trong vùng nóng không được đọc nữa được chép lại tối đa ba lần, và rời vùng nóng chậm nhất ở lượt đẩy thứ tư.
  7. Hạn mức vùng mới là 1 segment với `ram_segs` bằng 8 và bằng 16, là 3 segment với `ram_segs` bằng 32.
  8. Test tự giữ khoá của một bản ghi còn sống bằng cách ghi thẳng vào bảng khoá. Việc đẩy trong `tick` để lại bản ghi đó, ô của nó không đổi, và segment không được giải phóng. Nhả khoá rồi `tick`: segment được giải phóng. Trong lúc khoá còn bị giữ, đẩy khẩn bỏ qua segment đó và lấy segment kế trong hàng.
  9. Một lượt đẩy theo `tick` dừng giữa chừng (segment có hơn `TICK_BUDGET` bản ghi): `tick` đó phát một `WakeAt` tại `now.mono_ns + TICK_WAKE_NS`. Lúc đó gửi một PUT khi không còn segment rỗi: đẩy khẩn làm tiếp chính segment đang dở tới hết, và không bản ghi nào của nó bị xét hai lần. Khi không còn việc đẩy, `tick` không phát `WakeAt`.
  10. Sau nghiệm thu 3 và 5, `ram_drop_cold` và `ram_drop_expired` lớn hơn 0. Sau nghiệm thu 2, `ram_to_hot` lớn hơn 0.
- **Bất biến liên quan:** INV-3, INV-8, INV-15.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-2.4.

### T-2.6 Kiểm cấu trúc, kịch bản `cache-ram`, `mutants.sh`

- **Mục tiêu:** Shard thật chạy dưới bộ mô phỏng, và bộ mô phỏng chứng minh được rằng nó bắt lỗi của shard thật.
- **Đọc trước:** `sim.md` mục 2, 5, 6.4, 6.7, 7, 8, 10; `invariants.md` nhóm B.
- **Chạm file:** `crates/emberkv-core/src/check.rs`, `crates/emberkv-core/src/shard.rs`, `crates/emberkv-sim/src/scenario.rs`, `crates/emberkv-sim/src/runner.rs`, `crates/emberkv-sim/src/workload.rs`, `crates/emberkv-sim/tests/stage2_check.rs`, `scripts/mutants.sh`, `crates/emberkv-sim/mutants/T-2.6-a.patch` đến `T-2.6-d.patch`.
- **Hợp đồng:**
  - `Shard::check_invariants` gọi sang `check.rs`. Nó kiểm INV-7 (mỗi ô trỏ tới bản ghi hợp lệ, băm lại khớp bucket, tag, nhóm, và segment của nó không ở trạng thái `Free` hay `Reserved`), INV-8 (không hai ô cùng key; dùng `BTreeSet` các key), INV-15.
  - `Shard::check_quick` kiểm cùng các bất biến đó, nhưng với mỗi bản ghi chỉ đọc phần đầu và key: `ver`, các bit dự trữ, giới hạn độ dài, công thức `total_len`, băm của key. Nó không đọc value và không tính CRC (`sim.md` mục 6.4). Từ chặng này, bất biến cấu trúc nào được thêm thì thêm vào cả hai hàm.
  - Chuỗi lỗi của `check_invariants` bắt đầu bằng ID bất biến, ví dụ `INV-7: …`.
  - Kịch bản `cache-ram`:
    - máy là `Shard` với `ram_only = true`, `shard_id = 0`, `nshards = 1`, `ram_segs = 16`, `nbuckets = 64`, và `hash_seed` cố định của bảng key ép trùng tag ở `crates/emberkv-sim/src/workload.rs`;
    - chỉ nhóm cache; 64 đến 4096 key; value phần lớn từ 2 đến 8 KiB;
    - 20% lệnh PUT có TTL từ 1 đến 60 giây; có DELETE;
    - đồng hồ nhảy; có chế độ ép trùng tag; có đóng và mở kết nối; có lệnh cố ý sai (key rỗng, key hoặc value quá giới hạn);
    - không có đĩa, không có crash;
    - số bước mỗi seed được chọn sao cho RAM quay vòng ít nhất ba lần.
  - `run_seed` dựng `Shard` cho kịch bản `cache-ram`, với hàm mở máy gọi `Shard::open`.
  - Việc này đổi `DEFAULT_SCENARIO` trong `crates/emberkv-sim/src/scenario.rs` thành `cache-ram`, trong cùng commit.
  - `scripts/mutants.sh <T-N.x>|all` đúng hợp đồng ở `sim.md` mục 10: với từng file vá, tạo một bản sao của thư mục làm việc ở ngoài repo (kể cả thay đổi chưa commit, không giữ thời điểm sửa của file), áp file vá, build, chạy mô phỏng theo ba dòng chú thích đầu file, và đòi lần chạy thoát khác 0 với một trong các bất biến ở dòng `expect`. Thư mục làm việc không bị đổi. Dòng cuối khi mọi lỗi đều bị bắt: `MUTANTS OK <n>/<n>`.
  - Bốn lỗi cấy, mỗi lỗi một file vá `crates/emberkv-sim/mutants/T-2.6-<chữ>.patch`, với ba dòng đầu `# scenario: cache-ram`, `# seeds: 500`, và dòng `# expect:` theo bảng:

| File vá | Lỗi cấy vào lõi | `# expect:` |
|---|---|---|
| `T-2.6-a.patch` | PUT không gỡ ô cũ khi key đã có trong RAM | `INV-8, INV-3` |
| `T-2.6-b.patch` | GET không so key khi tag khớp | `INV-2` |
| `T-2.6-c.patch` | Bỏ kiểm hạn | `INV-5` |
| `T-2.6-d.patch` | Đẩy segment mà không gỡ ô | `INV-7` |

- **Nghiệm thu:**
  1. `emberkv-sim --seeds 0..2000 --scenario cache-ram` in dòng cuối `PASS 2000`.
  2. `scripts/mutants.sh T-2.6` in `MUTANTS OK 4/4`. Trước và sau lệnh, `git status --porcelain` cho cùng kết quả.
  3. Thêm tạm một file vá chỉ thêm một dòng chú thích vào lõi (không đổi hành vi): `scripts/mutants.sh T-2.6` thoát khác 0 và in tên file đó. Bỏ file đi thì lại qua.
  4. `scripts/sim.sh quick` in `SIM OK` với `DEFAULT_SCENARIO` mới: 200 seed `cache-ram`, mỗi seed chạy hai lần cho cùng `digest`.
  5. Test ở `crates/emberkv-sim/tests/stage2_check.rs` dựng lại bằng `Harness` từng kịch bản ở nghiệm thu 1 đến 6 của T-2.5 và gọi `check_invariants` sau mỗi kịch bản: đều qua.
  6. Một unit test trong `check.rs` làm hỏng tay chỉ mục (chèn một ô trỏ vào segment không có ảnh): `check_invariants` trả `Err` có chuỗi bắt đầu bằng `INV-7`. Một test nữa chèn ô thứ hai cho cùng một key: chuỗi bắt đầu bằng `INV-8`. `check_quick` cho cùng kết quả ở cả hai test. Lật một bit trong value của một bản ghi còn sống: `check_invariants` trả lỗi `INV-7`, còn `check_quick` trả `Ok`.
  7. Thời gian trung bình của một seed `cache-ram` (bản release, dòng tiến độ của `emberkv-sim --seeds 0..2000`) được ghi vào báo cáo việc, và không quá 2 giây trên một lõi (`sim.md` mục 7).
- **Bất biến liên quan:** INV-2, 3, 5, 7, 8, 13, 15, 22, 23.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-2.5.

### T-2.7 Giao thức

- **Mục tiêu:** Mã hoá và cắt khung, thuần, dùng chung cho server và client.
- **Đọc trước:** `protocol.md` toàn bộ; `architecture.md` mục 3.
- **Chạm file:** `crates/emberkv-proto/src/lib.rs`.
- **Hợp đồng:**

```rust
pub const PROTO_VER: u32 = 1;
pub const FRAME_REQ_MIN: u32 = 12;
pub const FRAME_REQ_MAX: u32 = 1_048_576;
pub const FRAME_RESP_MIN: u32 = 8;

#[repr(u8)] pub enum Opcode { Hello = 0, Get = 1, Put = 2, Delete = 3, Stats = 4 }
#[repr(u8)] pub enum Status { Ok = 0, NotFound = 1, ErrFull = 2, ErrTooLarge = 3, ErrBadRequest = 4,
                              ErrWrongShard = 5, ErrCorrupt = 6, ErrShuttingDown = 7, ErrNotReady = 8 }
pub struct RequestFrame { pub opcode: Opcode, pub class: Class, pub req_id: u32, pub ttl_s: u32,
                          pub key: Vec<u8>, pub value: Vec<u8> }
pub struct ResponseFrame { pub status: Status, pub req_id: u32, pub payload: Vec<u8> }
pub struct Hello { pub proto_ver: u32, pub shard_id: u16, pub nshards: u16, pub hash_seed: u64,
                   pub key_max: u16, pub val_max: u32 }
impl Hello { pub fn encode(&self, out: &mut Vec<u8>); pub fn decode(payload: &[u8]) -> Option<Hello>; }

pub enum Parsed<T> { NeedMore, Frame { frame: T, consumed: usize }, Fatal }     // Fatal: phải đóng kết nối
pub fn parse_request(buf: &[u8]) -> Parsed<Result<RequestFrame, (u32 /*req_id*/, Status)>>;
pub fn parse_response(buf: &[u8]) -> Parsed<ResponseFrame>;
pub fn encode_request(r: &RequestFrame, out: &mut Vec<u8>);
pub fn encode_response(r: &ResponseFrame, out: &mut Vec<u8>);
```

  - Bốn hằng trên chỉ được khai báo ở crate này (`protocol.md` mục 1). `Class`, `KEY_MAX`, `VAL_MAX` lấy từ `emberkv-hash`; crate này không khai báo lại.
  - Mã số của `Opcode` và `Status` theo hai bảng ở `protocol.md` mục 2 và 3. Lệnh không cần nhóm (`HELLO`, `STATS`) mang byte nhóm 0, tức `Class::Cache`.
  - `parse_request`: chưa đủ byte của khung là `NeedMore`. `frame_len` nhỏ hơn `FRAME_REQ_MIN` hoặc lớn hơn `FRAME_REQ_MAX` là `Fatal`. Khung đủ byte mà sai ở trường bên trong là `Frame` mang `Err((req_id, status))`, với `consumed` phủ trọn khung:
    - `ERR_BAD_REQUEST`: `opcode` lạ, `class` lạ, `key_len` vượt phần thân, `key_len` bằng 0 ở lệnh cần key, `key_len` khác 0 ở `HELLO` và `STATS`, byte thừa sau key ở lệnh không có value (GET, DELETE, `HELLO`, `STATS`);
    - `ERR_TOO_LARGE`: key dài hơn `KEY_MAX` hoặc value dài hơn `VAL_MAX`.

    Các điều kiện của `ERR_BAD_REQUEST` được xét trước.
  - `ttl_s` được giữ nguyên trong `RequestFrame`. Nơi dùng bỏ qua nó ở lệnh không phải PUT.
  - `parse_response`: `frame_len` nhỏ hơn `FRAME_RESP_MIN` hoặc vượt giới hạn của response ở `protocol.md` mục 1 là `Fatal`. Mã `status` lạ cũng là `Fatal`.
  - `Hello::encode` nối đúng 24 byte theo bảng ở `protocol.md` mục 4. `Hello::decode` trả `None` khi payload không dài đúng 24 byte.
- **Nghiệm thu:**
  1. Mã hoá rồi cắt khung cho lại đúng request và response, mọi lệnh.
  2. Đưa vào từng byte một: `NeedMore` cho tới byte cuối, rồi đúng một khung.
  3. Hai khung dính liền: cắt được lần lượt, `consumed` đúng.
  4. Request có `frame_len` nhỏ hơn `FRAME_REQ_MIN` hoặc lớn hơn `FRAME_REQ_MAX`: `Fatal`. Response có `frame_len` nhỏ hơn `FRAME_RESP_MIN` hoặc vượt giới hạn: `Fatal`.
  5. `opcode` lạ, `class` lạ, `key_len` vượt phần thân, `key_len` bằng 0 ở GET, `key_len` khác 0 ở `STATS`, byte thừa sau key ở GET: `Frame` mang lỗi `ERR_BAD_REQUEST` kèm đúng `req_id`.
  6. 100 000 bộ đệm ngẫu nhiên không làm hoảng loạn.
  7. PUT có key `KEY_MAX + 1` byte, hoặc value `VAL_MAX + 1` byte, trong một khung hợp lệ: `Frame` mang lỗi `ERR_TOO_LARGE` kèm đúng `req_id`, và khung kế tiếp trong cùng bộ đệm vẫn cắt được.
  8. `Hello::encode` rồi `Hello::decode` cho lại đúng mọi trường; payload dài 24 byte; `decode` trên payload 23 byte và 25 byte trả `None`.
  9. Mã số của mọi biến thể `Opcode` và `Status` (ép sang `u8`) khớp hai bảng ở `protocol.md`.
- **Bất biến liên quan:** INV-22.
- **Review:** bắt buộc.
- **Phụ thuộc:** chặng 1.

### T-2.8 io_uring: vòng lặp và mạng cơ bản (nhận kết nối, đọc, cắt khung, ghi, `HELLO`)

- **Mục tiêu:** Lớp điều khiển thật chạy được một `Machine` qua mạng: nhận request, trả response.
- **Đọc trước:** `architecture.md` mục 2, 3, 4.3, 16; `protocol.md` mục 1 đến 5.
- **Chạm file:** `crates/emberkv-uring/src/driver.rs`, `crates/emberkv-uring/src/conn.rs`, `crates/emberkv-uring/tests/net.rs`.
- **Hợp đồng:**

```rust
pub struct Driver<M: Machine> { /* riêng tư */ }
impl<M: Machine> Driver<M> {
    pub fn new(machine: M, listen: std::net::SocketAddr, hello: Hello) -> std::io::Result<Self>;
    pub fn run(&mut self, stop: &std::sync::atomic::AtomicBool) -> std::io::Result<()>;
    pub fn local_addr(&self) -> std::net::SocketAddr;                       // địa chỉ đang nghe; cho biết cổng thật khi `listen` dùng cổng 0
}
```

  - `Driver::new` và `Driver::run` phải được gọi trên cùng một luồng (ràng buộc của cờ `SINGLE_ISSUER`).
  - Thêm `io-uring` và `libc` với phiên bản ở bảng của `architecture.md` mục 2. Mọi `unsafe` có chú thích `// SAFETY:`.
  - Bộ đệm của một lệnh đã nộp sống tới khi lệnh đó hoàn tất, kể cả khi `run` trả về sớm hoặc `Driver` bị huỷ (`architecture.md` mục 16, gạch đầu dòng "Tuổi thọ của bộ đệm").
  - Ring được mở theo `architecture.md` mục 16, gồm cả đường lùi khi kernel từ chối hai cờ.
  - Vòng lặp đúng bốn bước ở `architecture.md` mục 4.3; `tick` được gọi sau mỗi lô sự kiện.
  - Mạng: nghe ở `listen` bằng một socket có `SO_REUSEADDR` (`architecture.md` mục 16), nhận kết nối, đọc vào bộ đệm của kết nối, cắt khung bằng `parse_request`. Khung hợp lệ thành `Event::Request` với `Op` tương ứng (`Get`, `Put`, `Delete`, `Stats`). Khung mang lỗi từ `parse_request` được trả lời thẳng bằng mã lỗi đó, không qua máy. Kết quả `Parsed::Fatal` thì đóng kết nối đó. Kết nối đóng thì đưa `Event::ConnClosed` vào máy.
  - `Action::Reply` được đổi thành `ResponseFrame` theo bảng trạng thái ở `protocol.md` mục 3 (`Value` và `Stats` là `OK` kèm payload), mã hoá bằng `encode_response`, rồi ghi ra đúng kết nối.
  - `HELLO` được trả lời ngay tại đây: `OK` với payload là `hello.encode`. Máy không thấy lệnh này.
  - `Time` đưa vào máy là đồng hồ thô, không kẹp (lõi tự kẹp): `mono_ns` tăng đơn điệu, `wall_s` là giây Unix. Ở việc này lấy bằng `std::time`; T-2.9 chuyển sang `sys::now`.
  - Ở việc này, khi `stop` bật thì `run` trả `Ok(())` ở vòng lặp kế tiếp. Vòng lặp không ngủ lâu tới mức bỏ lỡ cờ: `run` trả về trong vòng 1 giây kể từ lúc cờ bật, dù không có sự kiện nào.
  - `WakeAt`, `Stopped`, `Fatal` và trình tự dừng đầy đủ thuộc T-2.9; ở việc này `Driver` bỏ qua ba hành động đó.
  - Ở chặng này gặp `Action::Read`, `Write`, `Sync`, `Trim` thì `run` trả `Err` với thông báo "chưa hỗ trợ".
  - Test tích hợp nói chuyện với `Driver` bằng `std::net::TcpStream` và các hàm của `emberkv-proto`. Thư viện client có từ T-2.10.
- **Nghiệm thu:**
  1. Test tích hợp: một `Machine` giả chỉ vọng lại request; 1 000 request gửi dồn trên một kết nối nhận đủ 1 000 trả lời đúng `req_id`.
  2. 64 kết nối đồng thời, mỗi cái 1 000 request: đủ trả lời, không treo.
  3. Client đóng kết nối giữa chừng: server không hoảng loạn, máy nhận `ConnClosed`.
  4. Khung có `frame_len` sai: kết nối bị đóng, các kết nối khác không ảnh hưởng.
  5. Khung mang lỗi bên trong (`opcode` lạ): client nhận `ERR_BAD_REQUEST` với đúng `req_id`, kết nối được giữ, và máy không nhận `Request` nào cho khung đó.
  6. Gửi `HELLO`: nhận `OK` với payload giải mã ra đúng `Hello` đã truyền cho `Driver::new`; máy không nhận `Request` nào.
  7. Bật `stop` khi không có kết nối nào: `run` trả `Ok(())` trong vòng 1 giây.
  8. Huỷ `Driver` khi 64 kết nối còn mở và mỗi kết nối còn một lệnh đọc đang chờ, rồi client gửi thêm dữ liệu vào các kết nối đó. Lặp 100 lần: không treo, không hoảng loạn. Chú thích `// SAFETY:` ở chỗ nộp lệnh nêu rõ điều gì giữ bộ đệm sống trong trường hợp này.
- **Bất biến liên quan:** INV-22.
- **Review:** bắt buộc (có `unsafe`).
- **Phụ thuộc:** T-2.7.

### T-2.9 io_uring: hẹn giờ, dồn ứ, dừng, `Fatal`, module `sys`

- **Mục tiêu:** Phần còn lại của lớp điều khiển ở chặng này: mốc `WakeAt`, giới hạn request chưa trả lời, trình tự dừng, lỗi chết, và các lời gọi `libc` bọc thành hàm an toàn.
- **Đọc trước:** `architecture.md` mục 3, 4.2, 4.3, 16, 17; `protocol.md` mục 5.
- **Chạm file:** `crates/emberkv-uring/src/sys.rs`, `crates/emberkv-uring/src/driver.rs`, `crates/emberkv-uring/src/conn.rs`, `crates/emberkv-uring/tests/flow.rs`, `crates/emberkv-uring/tests/signal.rs`.
- **Hợp đồng:**

```rust
// crates/emberkv-uring/src/sys.rs: mọi lời gọi libc về tín hiệu và đồng hồ nằm ở đây, bọc thành hàm an toàn
/// Đồng hồ thô: mono_ns từ CLOCK_MONOTONIC, wall_s từ CLOCK_REALTIME. Không kẹp.
pub fn now() -> Time;
/// Cài bộ xử lý cho SIGINT và SIGTERM. Cả hai tín hiệu bật cờ được trả về. Gọi nhiều lần trả cùng một cờ.
pub fn stop_flag() -> std::io::Result<&'static std::sync::atomic::AtomicBool>;
```

  - `unsafe` của dự án chỉ có ở `emberkv-buf` và `emberkv-uring`. Mọi lời gọi `libc` nằm trong module `emberkv_uring::sys` và được bọc thành hàm an toàn; hai hàm trên là phần của chặng 2. Crate khác cần tín hiệu hay đồng hồ thì gọi chúng.
  - Từ việc này `Driver` lấy `Time` từ `sys::now`.
  - Hẹn giờ: sau một `Action::WakeAt { mono_ns }`, vòng lặp thức dậy không muộn hơn mốc sớm nhất đang chờ và gọi `tick`.
  - Dồn ứ: một kết nối có `CONN_PENDING_MAX` request chưa trả lời thì `Driver` ngừng đọc kết nối đó, và đọc tiếp khi con số này giảm. Một request là "chưa trả lời" khi nó đã được đưa vào máy mà byte cuối của response chưa được ghi vào socket.
  - Dừng: khi `stop` bật, đưa `Event::Shutdown` vào máy, chạy tiếp tới khi nhận `Action::Stopped`, rồi `run` trả `Ok(())`. Tín hiệu tới giữa lúc ring đang chờ làm lời gọi chờ trả `EINTR`; `run` không được trả `Err` vì chuyện đó (`architecture.md` mục 16).
  - `Action::Fatal`: `run` trả `Err` kèm lý do.
- **Nghiệm thu:**
  1. Máy giả trả payload 8 KiB cho mỗi request, để bộ đệm socket đầy. Một kết nối gửi 2 000 request mà không đọc trả lời: số request máy đã nhận không bao giờ vượt số response đã ghi xong cộng `CONN_PENDING_MAX`. Khi client đọc, phần còn lại được xử lý và client nhận đủ 2 000 trả lời.
  2. `WakeAt` sau 5 ms: `tick` được gọi lại trong khoảng 5 đến 50 ms.
  3. Bật `stop` khi không có kết nối nào: máy nhận `Event::Shutdown`, và `run` trả `Ok(())` trong vòng 1 giây sau khi máy phát `Stopped`.
  4. Máy giả phát `Action::Fatal { reason }`: `run` trả `Err`, và thông báo lỗi chứa `reason`.
  5. `sys::now` gọi hai lần liên tiếp: `mono_ns` không giảm; `wall_s` lệch không quá 1 giây so với `std::time::SystemTime`.
  6. Sau `sys::stop_flag`, một `SIGTERM` gửi tới chính tiến trình test bật cờ, và tiến trình không bị giết. Gọi `stop_flag` lần hai trả cùng một cờ. Với một `Driver` đang chạy mà không có sự kiện nào, `SIGTERM` làm `run` trả `Ok(())`, không phải `Err`. Cờ dừng dùng chung cho cả tiến trình và không tắt lại được, nên mọi phép thử có gửi tín hiệu nằm trong một test duy nhất, ở một file test riêng (`crates/emberkv-uring/tests/signal.rs`).
- **Bất biến liên quan:** INV-22.
- **Review:** bắt buộc (có `unsafe`).
- **Phụ thuộc:** T-2.8.

### T-2.10 Server và client một shard

- **Mục tiêu:** Chạy được `emberkv-server run --ram-only` và nói chuyện với nó bằng thư viện client.
- **Đọc trước:** `architecture.md` mục 3, 4.1, 17; `protocol.md` mục 4, 5; `formats.md` mục 2, 5.
- **Chạm file:** `crates/emberkv-server/src/lib.rs`, `crates/emberkv-server/src/main.rs`, `crates/emberkv-server/tests/ram_only.rs`, `crates/emberkv-client/src/lib.rs`.
- **Hợp đồng:**
  - Dòng lệnh đúng `architecture.md` mục 17: `emberkv-server run --ram-only --port <cổng gốc> --ram-gb <g> --max-keys <k> [--hash-seed <s>]`. `--ram-only` luôn chạy đúng một shard (`nshards = 1`); `--hash-seed` mặc định 0. Tham số sai thì in cách dùng và thoát với mã 2.
  - `main.rs` chỉ phân tích dòng lệnh rồi gọi vào `lib.rs`. `emberkv-server` có `#![forbid(unsafe_code)]`. `emberkv-server` phụ thuộc `emberkv-proto` (để dựng `Hello`), và dùng `emberkv-client` làm dev-dependency cho test tích hợp.
  - `ShardConfig` của lần chạy: `shard_id = 0`, `ram_only = true`, `nshards = 1`, `hash_seed` từ `--hash-seed`, `nbuckets = ceil(max_keys / SLOTS_PER_BUCKET)`, `ram_segs` là số segment `SEG_SIZE` vừa trong `--ram-gb` GiB. Ba núm của checkpoint nhận giá trị mặc định.
  - Server gọi `Shard::open` với `Time` lấy từ `emberkv_uring::sys::now`. `open` phát `Fatal` thì in lý do ra stderr và thoát với mã 1.
  - Server dựng `Hello { proto_ver: PROTO_VER, shard_id: 0, nshards: 1, hash_seed, key_max: KEY_MAX, val_max: VAL_MAX }` và truyền cho `Driver::new`. Shard nghe ở cổng `<cổng gốc>`. `Driver::new` và `Driver::run` được gọi trên cùng một luồng.
  - Cờ dừng lấy từ `emberkv_uring::sys::stop_flag`: `SIGINT` và `SIGTERM` bật cờ. `Driver::run` trả `Ok` thì thoát với mã 0. Trả `Err` (gồm cả `Action::Fatal`) thì in lý do ra stderr và thoát với mã 1.
  - Client:

```rust
pub struct Reply { pub status: Status, pub payload: Vec<u8> }

pub struct Client { /* riêng tư */ }
impl Client {
    pub fn connect(host: &str, port_base: u16) -> std::io::Result<Client>;
    pub fn get(&mut self, class: Class, key: &[u8]) -> std::io::Result<Result<Option<Vec<u8>>, Status>>;
    pub fn put(&mut self, class: Class, key: &[u8], value: &[u8], ttl_s: u32) -> std::io::Result<Result<(), Status>>;
    pub fn delete(&mut self, class: Class, key: &[u8]) -> std::io::Result<Result<(), Status>>;
    pub fn stats(&mut self, shard: u16) -> std::io::Result<String>;
    pub fn pipeline(&mut self) -> Pipeline<'_>;
}

pub struct Pipeline<'a> { /* riêng tư */ }
impl Pipeline<'_> {
    pub fn get(&mut self, class: Class, key: &[u8]) -> usize;        // trả số thứ tự của lệnh trong lô
    pub fn put(&mut self, class: Class, key: &[u8], value: &[u8], ttl_s: u32) -> usize;
    pub fn delete(&mut self, class: Class, key: &[u8]) -> usize;
    pub fn finish(self) -> std::io::Result<Vec<Reply>>;              // theo đúng thứ tự đã thêm
}
```

  - `Class` và `KeyHash` lấy từ `emberkv-hash`; `Status` và các hàm khung lấy từ `emberkv-proto`.
  - `Client::connect` gọi `HELLO` tới cổng gốc để lấy `nshards` và `hash_seed`, rồi mở một kết nối tới mỗi shard. `proto_ver` khác `PROTO_VER` là lỗi. Mỗi lệnh tính băm bằng `key_hash` và chọn shard bằng `KeyHash::shard`. Ở chặng này `nshards = 1`, nên mọi lệnh tới shard 0; định tuyến nhiều shard thuộc chặng 8.
  - `Client::get` trả `Ok(Some(v))` khi `OK`, `Ok(None)` khi `NOT_FOUND`, `Err(status)` khi nhận mã lỗi. `put` và `delete` trả `Ok(())` khi `OK`, `Err(status)` khi nhận mã khác.
  - `stats(shard)` gửi `STATS` tới shard đó và trả văn bản bộ đếm. Shard không tồn tại, hoặc response không phải `OK`, là lỗi `std::io::Error`.
  - `Pipeline::finish` gửi cả lô rồi đọc đủ trả lời, ghép với lệnh bằng `req_id`. Nơi gọi giữ mỗi lô dưới giới hạn request chưa trả lời của một kết nối (`protocol.md` mục 5), nếu không hai đầu có thể cùng chờ nhau.
- **Nghiệm thu:**
  1. Test tích hợp khởi động server trên một cổng rỗi, chạy PUT, GET, DELETE, TTL qua client, rồi dừng server bằng tín hiệu.
  2. `stats` trả văn bản có `get_cache`, `put_cache`, `index_used_slots`.
  3. Server thoát với mã 0 trong vòng 2 giây sau `SIGTERM`.
  4. `Client::get` với nhóm bền trả `Ok(Err(Status::ErrBadRequest))`. `Client::get` một key chưa có trả `Ok(Ok(None))`.
  5. Một lô 1 000 lệnh PUT rồi một lô 1 000 lệnh GET qua `Pipeline`: mỗi `finish` trả đủ 1 000 `Reply`, theo đúng thứ tự đã thêm.
  6. Chạy server thiếu `--port`: in cách dùng, mã thoát 2.
- **Bất biến liên quan:** INV-22.
- **Review:** không cần.
- **Phụ thuộc:** T-2.6, T-2.9.

### T-2.11 Máy phát tải tối thiểu và phép đo H1

- **Mục tiêu:** Đo RAM của chỉ mục cho mỗi key, và có một con số thông lượng để tham khảo.
- **Đọc trước:** `design.md` mục 6; `architecture.md` mục 17, 19.
- **Chạm file:** `crates/emberkv-bench/src/lib.rs`, `crates/emberkv-bench/src/main.rs`, `crates/emberkv-bench/src/hist.rs`, `scripts/bench.sh`.
- **Hợp đồng:**
  - Dòng lệnh theo `architecture.md` mục 17: `emberkv-bench <lệnh con> --host <máy, mặc định 127.0.0.1> --port <cổng gốc> …`. `main.rs` chỉ phân tích dòng lệnh rồi gọi vào `lib.rs`. Mọi lệnh con nói chuyện với server qua `emberkv-client`.
  - `emberkv-bench fill --keys <n> --key-size <k> --value-size <v> --class cache`: PUT `n` key khác nhau. Gửi theo lô nhỏ hơn giới hạn request chưa trả lời của một kết nối (`protocol.md` mục 5).
  - `emberkv-bench mix --keys <n> --get-pct <p> --seconds <s> --conns <c> --zipf <θ>`: chạy vòng kín trên `c` kết nối, rồi in bốn dòng `tên=giá trị`: `ops_per_s`, `p50_us`, `p99_us`, `p999_us`.
  - Bộ đo phân vị tự viết, ở `hist.rs`:

```rust
pub struct Histogram { /* riêng tư */ }
impl Histogram {
    pub fn new() -> Histogram;
    pub fn record(&mut self, nanos: u64);
    pub fn merge(&mut self, other: &Histogram);        // gộp kết quả của nhiều kết nối
    pub fn percentile(&self, p: f64) -> u64;           // p trong (0, 100]; trả nano giây
    pub fn count(&self) -> u64;
}
impl Default for Histogram;
```

    Các ngăn theo thang log: 128 ngăn con cho mỗi luỹ thừa của 2, nên sai số tương đối của mỗi ngăn không quá 1%. Phủ từ 1 micro giây tới 100 giây; mẫu ngoài khoảng được dồn vào ngăn đầu hoặc ngăn cuối.
  - `scripts/bench.sh h1`: khởi động server `--ram-only` với `--max-keys` là 10 triệu, nạp đủ 10 triệu key với value 16 byte (RAM phải đủ để không key nào bị đẩy), đọc `STATS`, in H1 = `index_bytes / index_used_slots`. Script kiểm `index_used_slots` bằng 10 triệu trước khi in; khác thì thoát khác 0. Script chỉ in con số đo được và không tự so với ngưỡng.
- **Nghiệm thu:**
  1. `scripts/bench.sh h1` chạy tới cuối và in H1 = `index_bytes / index_used_slots`.
  2. `mix` chạy 30 giây với 16 kết nối không có lỗi và in đủ bốn dòng.
  3. Với 1 000 000 mẫu sinh từ một bộ sinh cố định, trải nhiều bậc độ lớn: p50, p99, p99,9 của `Histogram` lệch không quá 1% so với giá trị tính bằng cách sắp xếp.
  4. Hai `Histogram` nhận hai nửa của cùng một dãy mẫu rồi `merge`: mọi phân vị bằng với một `Histogram` nhận cả dãy.
- **Bất biến liên quan:** không có.
- **Review:** không cần.
- **Phụ thuộc:** T-2.10.

## Cổng chặng

- `scripts/check.sh` in `CHECK OK`.
- `scripts/sim.sh full` chạy dòng `sim-full` dưới đây và in `SIM OK` kèm tổng số seed.
- sim-full: 20000 cache-ram
- `scripts/mutants.sh T-2.6` in `MUTANTS OK 4/4`.
- Phép đo H1 đã chạy và có trong báo cáo đóng chặng (ngưỡng: không lớn hơn 13 byte mỗi key khi kho chứa đủ `max_keys` key).
- Kết quả của `scripts/bench.sh h1` và của `emberkv-bench mix`, kèm cấu hình máy, có trong báo cáo đóng chặng `docs/reports/stage-2-close.md`.
- Review T-2.1, T-2.2, T-2.4, T-2.5, T-2.6, T-2.7, T-2.8, T-2.9 đạt.

## Rủi ro và điều cần người quyết

- **H1 `TRƯỢT`.** Tính toán cho khoảng 12,9 byte mỗi key. Nếu đo ra cao hơn 13, kiểm việc trả bucket tràn về danh sách rỗi trước khi nghĩ tới đổi cấu trúc bucket. Kết quả `TRƯỢT` hay `CHƯA KẾT LUẬN` không chặn việc đóng chặng; không đổi ngưỡng sau khi đã thấy số.
- **io_uring trên WSL2.** Nếu kernel từ chối cờ `DEFER_TASKRUN`, lớp điều khiển phải tự lùi về cấu hình không có cờ đó (`architecture.md` mục 16).
- **Thông lượng thấp bất ngờ.** Chặng này chưa tối ưu gì. Chỉ điều tra nếu thấp hơn 100 000 thao tác mỗi giây trên một lõi.
