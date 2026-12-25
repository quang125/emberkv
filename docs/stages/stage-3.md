# Chặng 3: Log bền D0

Trạng thái spec: ĐÃ DUYỆT

## Mục tiêu

Nhóm bền hoạt động và sống sót qua crash, trong bộ mô phỏng. Lệnh bền được ghi nối vào log D0, commit theo lô, và chỉ được xác nhận sau fsync. Khôi phục chạy lại toàn bộ chuỗi D0 từ đầu. Chưa có checkpoint, chưa đọc nguội, chưa chạy trên file thật.

## Phạm vi

- Làm: phần SSD của `segtab`, `superblock`, `io` (bảng I/O đang chờ), `commit`, lệnh nhóm bền trong `ops`, `recover` (chạy lại toàn bộ), kịch bản `durable-basic` với crash trên shard thật.
- Không làm: đẩy ảnh D0 khỏi RAM, đọc SSD để phục vụ lệnh, dòng cache trên SSD, checkpoint, bộ dọn, I/O file thật.

Hai giới hạn tạm của chặng này:

- Mọi segment D0 giữ ảnh trong RAM mãi. Ảnh của segment D0 đã bền hết vẫn vào hàng vùng mới (`architecture.md` mục 10.3), nhưng bộ đẩy bỏ qua nó vì chưa có đường đọc SSD. RAM hết chỗ cho ảnh D0 thì lệnh bền nhận `ERR_FULL`.
- Khi khôi phục, mỗi segment D0 được đọc lên và giữ làm ảnh, nên bước xác minh luôn so key trong RAM.

## Việc

Sáu việc, làm theo số thứ tự. Quy ước chung của chặng này:

- Quy ước về `pub`, về derive và về tiêu chí chạy bằng lệnh giống chặng 2 (`docs/stages/stage-2.md`, đầu mục "Việc").
- Unit test nằm trong chính file nguồn của việc. Test cần đĩa giả đặt ở `crates/emberkv-sim/tests/stage3_*.rs` và dùng `Harness` (`docs/stages/stage-1.md`, T-1.8). Thứ được thử không phải một `Machine` (hàm `format`, `D0Log`) thì test gọi thẳng `SimDisk`.
- Lần ghi mất, lần ghi rách và byte rác trên đĩa được dựng bằng `Harness::crash` với một `CrashProfile` ép một số phận, hoặc bằng `SimDisk::poke` cùng các hàm `encode_seg_header` và `encode`.
- Số segment một checkpoint cần ở chặng này là `N = 0`. Theo bảng ở `architecture.md` mục 7.2 và các hằng ở `formats.md` mục 1, các mức dự trữ là: `RESERVE_CKPT = 2`, `RESERVE_CLEAN = 6`, `RESERVE_DELETE = 8`, `RESERVE_PUT = 10`.
- Mọi bản ghi và mọi phần đầu segment ghi trong một lần chạy mang `epoch` của lần chạy đó (`formats.md` mục 8.1).

### T-3.1 Segment SSD, superblock, tạo kho

- **Mục tiêu:** Cấp phát segment SSD, đọc ghi superblock, và thủ tục tạo một kho mới.
- **Đọc trước:** `formats.md` mục 7.1, 7.5, 8; `architecture.md` mục 7.1, 7.2, 7.3, 8.1, 17.
- **Chạm file:** `crates/emberkv-core/src/superblock.rs`, `crates/emberkv-core/src/segtab.rs`, `crates/emberkv-sim/tests/stage3_format.rs`.
- **Hợp đồng:**

```rust
// superblock.rs
pub struct Superblock { pub shard_id: u16, pub nshards: u16, pub store_id: [u8; 16], pub hash_seed: u64,
                        pub ssd_segs: u32, pub nbuckets: u32, pub sb_seq: u64, pub clean: bool,
                        pub ckpt_first_seg: Option<SegId>, pub d0_first_seg: SegId, pub ckpt_lsn: Lsn, pub wall_floor: u32,
                        pub epoch: u32 }
pub fn encode_superblock(sb: &Superblock, out: &mut [u8; 4096]);
pub fn decode_superblock(buf: &[u8]) -> Result<Superblock, RecordError>;
pub fn pick_superblock(a: &[u8], b: &[u8]) -> Option<Superblock>;       // bản hợp lệ có sb_seq lớn nhất
pub fn superblock_offset(sb_seq: u64) -> u64;                           // lẻ: 0; chẵn: 4096

pub struct FormatConfig { pub shard_id: u16, pub nshards: u16, pub ssd_segs: u32, pub nbuckets: u32 }
/// Phát các hành động ghi một kho mới: hai superblock, rồi Sync. Không ghi gì vào vùng segment.
pub fn format(cfg: &FormatConfig, store_id: [u8; 16], hash_seed: u64, now: Time, out: &mut Vec<Action>);

// segtab.rs
impl SegTab {
    pub fn set_epoch(&mut self, epoch: u32);                                    // epoch ghi vào phần đầu của segment mở sau đó
    pub fn alloc_ssd(&mut self, stream: Stream, now: Time) -> Option<SegId>;    // theo mức dự trữ ở mục 7.2
    pub fn reserve_ssd(&mut self, stream: Stream) -> Option<SegId>;             // trạng thái Reserved
    pub fn open_reserved(&mut self, seg: SegId, first_lsn: Lsn, next_seg: Option<SegId>, chain_seq: u64, now: Time) -> bool;
    pub fn ssd_free(&self) -> u32;
}
```

  - `Superblock` theo bảng ở `formats.md` mục 8.1. `ckpt_first_seg` là `None` khi trên đĩa là `NONE_U32`.
  - `decode_superblock`: `buf` ngắn hơn 4096 byte là `TooShort`; sai `magic` là `BadMagic`; `ver` khác 1 là `BadVersion`; phần dự trữ khác 0 là `BadReserved`; `seg_size` khác `SEG_SIZE`, `block` khác `BLOCK`, hoặc `ssd_segs` lớn hơn `MAX_SSD_SEGS` là `BadLimits`; sai `crc` là `BadCrc`.
  - `format` nằm ở `superblock.rs`. Nó phát đúng ba hành động: `Write` bản A (offset 0, `sb_seq = 1`, `IoId(1)`), `Write` bản B (offset 4096, `sb_seq = 2`, `IoId(2)`), rồi `Sync` (`IoId(3)`). Hai bản giống nhau ở mọi trường khác: `epoch = 0`, `clean = 0`, `ckpt_first_seg = NONE_U32`, `d0_first_seg = 0`, `ckpt_lsn = 0`, `wall_floor = now.wall_s`.
  - `format` không ghi gì vào vùng segment, và giả định vùng đó toàn byte 0 (file vừa được tạo mới). Phần đầu của segment D0 đầu tiên xuống đĩa cùng commit đầu tiên, như mọi segment D0 khác.
  - `format` không phải là một máy trạng thái. Nơi gọi thực hiện ba hành động lần lượt và chờ từng hành động hoàn tất: `Sync` chỉ được nộp sau khi cả hai `Write` đã hoàn tất.
  - `ssd_segs` lớn hơn `MAX_SSD_SEGS`: `format` chỉ phát một `Action::Fatal`.
  - Phần SSD của `SegTab`: danh sách rỗi là `BTreeSet<SegId>`, luôn lấy mã nhỏ nhất. `alloc_ssd` và `reserve_ssd` chỉ cấp khi số segment rỗi lớn hơn mức dự trữ áp cho dòng đó (`architecture.md` mục 7.2): CKPT là 0; D1, D2 là `RESERVE_CKPT`; D0 là `RESERVE_CLEAN`; dòng C là `RESERVE_PUT`. Lúc cấp, `SegMeta` ghi `free_at_alloc` (số segment rỗi ngay trước khi cấp) và `reserve_at_alloc` (mức vừa áp).
  - `alloc_ssd`: `Free` sang `Open`. Segment có ảnh `Mutable` đã xoá trắng, phần đầu như của segment RAM (`first_lsn = 0`, `next_seg = NONE_U32`, `chain_seq = 0`), và `fill = 64`. Ảnh tính vào `ram_segs`, trừ dòng CKPT (`architecture.md` mục 8.1); không còn segment RAM cho ảnh thì trả `None` và không lấy segment SSD nào.
  - `reserve_ssd`: `Free` sang `Reserved`, chưa có ảnh. D0 dùng nó để đặt trước segment kế tiếp.
  - `open_reserved`: `Reserved` sang `Open`. Nó cấp ảnh `Mutable` đã xoá trắng, ghi phần đầu vào ảnh (`seg_seq` kế tiếp của shard, `epoch` hiện tại, `store_id`, `created_s = now.wall_s`, cùng `first_lsn`, `next_seg`, `chain_seq` đã cho), và đặt `fill = 64`. Nó trả `false` và không đổi gì khi `seg` không ở `Reserved`, hoặc khi không còn segment RAM cho ảnh.
  - `set_epoch` đặt epoch mà `SegTab` ghi vào phần đầu của mọi segment mở sau đó, RAM lẫn SSD. Trước lần gọi đầu tiên epoch là 0.
- **Nghiệm thu:**
  1. Mã hoá rồi giải mã superblock cho lại đúng mọi trường, gồm `epoch`; một mẫu byte cố định giải mã đúng. Sai `magic` trả `BadMagic`.
  2. `pick_superblock`: hai bản hợp lệ thì chọn `sb_seq` lớn hơn; một bản hỏng thì chọn bản kia; cả hai hỏng thì `None`.
  3. `superblock_offset(1) == 0`, `superblock_offset(2) == 4096`.
  4. `alloc_ssd` và `reserve_ssd` luôn trả mã nhỏ nhất còn rỗi và tôn trọng mức dự trữ: dòng C không lấy được khi số rỗi không lớn hơn `RESERVE_PUT`; D0 không lấy được khi số rỗi không lớn hơn `RESERVE_CLEAN`; D1 và D2 không lấy được khi số rỗi không lớn hơn `RESERVE_CKPT`; CKPT lấy được chừng nào còn segment rỗi.
  5. Sau `format` trên một `SimDisk` trống, đọc lại thấy hai superblock hợp lệ: bản A có `sb_seq = 1`, bản B có `sb_seq = 2`, mọi trường khác giống nhau (`epoch = 0`, `clean = 0`, không có checkpoint, `d0_first_seg = 0`, `ckpt_lsn = 0`). `format` không phát `Write` nào có offset từ `SEG_BASE`, và vùng segment vẫn toàn byte 0: chưa có phần đầu segment D0 nào trên đĩa.
  6. Segment SSD vừa cấp có `free_at_alloc` bằng số segment rỗi ngay trước khi cấp, `reserve_at_alloc` bằng mức của dòng nó, và `free_at_alloc > reserve_at_alloc`.
  7. `reserve_ssd` rồi `open_reserved`: segment sang `Open`; ảnh có phần đầu hợp lệ với đúng `first_lsn`, `next_seg`, `chain_seq` đã cho, `epoch` bằng giá trị của lần `set_epoch` gần nhất, `store_id` của `SegTab`, và `seg_seq` lớn hơn mọi `seg_seq` đã cấp trước đó, kể cả của segment RAM. `open_reserved` trên một segment `Free` trả `false`.
  8. `format` với `ssd_segs = MAX_SSD_SEGS + 1` chỉ phát một `Fatal`.
- **Bất biến liên quan:** INV-16, INV-19.
- **Review:** bắt buộc.
- **Phụ thuộc:** chặng 2.

### T-3.2 Log D0 và commit

- **Mục tiêu:** Nối bản ghi vào D0 và đưa chúng xuống đĩa theo lô.
- **Đọc trước:** `architecture.md` mục 4.1 (quy ước về `Sync`), 9.5, 10; `formats.md` mục 7.1, 7.4, 7.5.
- **Chạm file:** `crates/emberkv-core/src/commit.rs`, `crates/emberkv-core/src/io.rs`, `crates/emberkv-core/src/segtab.rs`, `crates/emberkv-sim/tests/stage3_commit.rs`.
- **Hợp đồng:**

```rust
// io.rs: bảng I/O đang chờ
pub struct IoTable { /* riêng tư */ }                                  // slab
impl IoTable {
    pub fn new() -> IoTable;
    pub fn alloc(&mut self, purpose: IoPurpose) -> IoId;
    pub fn take(&mut self, io: IoId) -> Option<IoPurpose>;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
}
pub enum IoPurpose { /* biến thể thêm dần theo chặng: CommitWrite, CommitSync, BootRead, SbWrite, SbSync, GetRead, VerifyRead, SegWrite, BgRead, CkptWrite, CkptSync */ }

// commit.rs
pub struct D0Record<'a> { pub expire_at: u32, pub tombstone: bool, pub key: &'a [u8], pub value: &'a [u8] }

pub struct D0Log { /* riêng tư */ }
impl D0Log {
    pub fn new(first_seg: SegId, epoch: u32) -> D0Log;                                   // kho vừa tạo
    pub fn resume(tail: Addr, reserved: Option<SegId>, next_lsn: Lsn, chain_seq: u64, epoch: u32) -> D0Log;   // sau khôi phục
    /// Nối một bản ghi; LSN kế tiếp chỉ được cấp khi nối thành công. None nếu không nối được.
    pub fn append(&mut self, segtab: &mut SegTab, rec: &D0Record, now: Time) -> Option<(Lsn, Addr)>;
    /// Bắt đầu một commit nếu đủ điều kiện. Trả true nếu đã phát hành động.
    pub fn pump(&mut self, segtab: &mut SegTab, io: &mut IoTable, out: &mut Vec<Action>) -> bool;
    pub fn on_write_done(&mut self, io: IoId, out: &mut Vec<Action>);
    /// Trả mốc LSN mới đã bền.
    pub fn on_sync_done(&mut self, io: IoId, segtab: &mut SegTab) -> Lsn;
    pub fn durable_lsn(&self) -> Lsn;
    pub fn in_flight(&self) -> bool;
}
```

  - `IoTable` là slab. `alloc` cấp một `IoId` không trùng với `IoId` nào còn đang chờ; `take` lấy mục ra và trả mục đích của nó, hoặc `None` với `IoId` lạ. Việc này tạo hai biến thể `CommitWrite` và `CommitSync` của `IoPurpose`; T-3.4 thêm `BootRead`, `SbWrite`, `SbSync`; các biến thể còn lại thuộc chặng sau. Trường của mỗi biến thể do việc tạo nó đặt.
  - Trạng thái segment do nơi gọi dựng sẵn trong `SegTab` trước khi tạo `D0Log`:
    - `D0Log::new(first_seg, epoch)`: `first_seg` đang `Reserved` cho D0. Lần `append` đầu tiên mở nó với `chain_seq = 1` và `first_lsn = 1`. LSN đầu tiên được cấp là 1.
    - `D0Log::resume(tail, reserved, next_lsn, chain_seq, epoch)`: `chain_seq` là của segment chứa `tail`. Hoặc segment đó đang `Open` (có ảnh, `fill` bằng offset của `tail`) và `reserved` là segment `Reserved` kế tiếp của nó; hoặc segment đó đang `Reserved`, `tail` ở offset 64 và `reserved` là `None`, khi đó lần `append` đầu tiên mở nó với `chain_seq` đã cho.
  - `append` dựng một bản ghi nhóm bền từ `D0Record`: `lsn` kế tiếp, `epoch` của `D0Log`, không có `home`. Bản ghi được nối tại `fill` của segment D0 đang mở.
  - Mở một segment D0 (lần nối đầu tiên, hoặc khi `fill + total_len > SEG_SIZE`): trước hết đặt trước segment kế tiếp bằng `reserve_ssd(Stream::D0)`, rồi gọi `open_reserved` với `next_seg` là segment vừa đặt trước và `chain_seq` bằng của segment trước cộng 1. Segment cũ, nếu có, được đóng (`seal`). Không đặt trước được segment kế tiếp, hoặc `open_reserved` trả `false`, thì không mở: `append` trả `None`, không cấp LSN, và mọi trạng thái giữ nguyên.
  - Phần đầu của một segment D0, kèm `next_seg` đã đặt trước, nằm trong ảnh từ lúc mở và xuống đĩa trong lần ghi đầu tiên vào segment đó. Điều này đúng cho cả segment D0 đầu tiên của kho.
  - Điều kiện bắt đầu một commit (`architecture.md` mục 10.2 bước 1): không có commit đang chạy, và có ít nhất một bản ghi chưa nộp. Segment chỉ mới có phần đầu thì chưa có gì để nộp.
  - Đoạn ghi của mỗi segment trong một lô là `[flushed, round_up(fill, BLOCK))`, được chép sang một `AlignedBuf` mới.
  - Sau khi nộp, `fill` của segment đang mở bằng `flushed`: bản ghi kế tiếp bắt đầu ở một khối mới.
  - `pump` cấp qua `IoTable` một `IoId` cho mỗi `Write` của lô (`CommitWrite`) và một `IoId` cho `Sync` của lô (`CommitSync`). `Sync` chỉ được phát sau khi mọi `WriteDone` của lô đã về; `on_write_done` phát nó bằng `IoId` đã cấp sẵn.
  - `on_sync_done` đặt `durable_lsn` bằng LSN cuối của lô, và `durable` của các segment trong lô bằng `flushed` lúc nộp.
  - `on_write_done` và `on_sync_done` chỉ nhận sự kiện không mang lỗi. Sự kiện mang lỗi do `Shard::handle` xử lý ở T-3.3.
- **Nghiệm thu:**
  1. Nối ba bản ghi rồi `pump`: một `Write` bắt đầu ở offset 0 của segment (gồm phần đầu segment), có độ dài bội của `BLOCK`; sau `WriteDone` có đúng một `Sync`; sau `SyncDone`, `durable_lsn` bằng 3.
  2. Nối thêm trong lúc commit đang chạy: `pump` không phát gì; sau `SyncDone`, `pump` phát lô kế tiếp, và lô đó bắt đầu ở một khối mới.
  3. Nối cho tới khi tràn segment: segment kế tiếp chính là segment đã đặt trước; phần đầu của nó có `chain_seq` bằng của segment trước cộng 1, `seg_seq` lớn hơn của segment trước, và `next_seg` mới; lô vắt qua hai segment phát hai `Write` và một `Sync`.
  4. Duyệt ảnh của một segment D0 bằng `walk_segment` trả đúng mọi bản ghi theo thứ tự LSN, nhảy qua phần đệm. Mọi bản ghi và phần đầu segment mang `epoch` đã truyền cho `D0Log`.
  5. Không `Write` nào chạm vào một khối đã nộp trước đó: test ở `crates/emberkv-sim/tests/stage3_commit.rs` nộp mọi `Write` của nhiều lô liên tiếp vào `SimDisk::submit_write` và không lần nào bị từ chối.
  6. Số segment rỗi không lớn hơn `RESERVE_CLEAN` lúc cần mở segment mới: `append` trả `None` và không cấp LSN. Một bản ghi nhỏ hơn, còn vừa segment đang mở, sau đó vẫn nối được và nhận LSN liền kề với LSN trước.
  7. `D0Log::resume` trên một segment `Open` chỉ có phần đầu (`fill = 64`, `flushed = 0`): `pump` không phát gì cho tới khi có bản ghi được nối; lô đầu tiên sau đó ghi từ offset 0 của segment.
  8. `IoTable`: `take` trả đúng mục đích đã `alloc`; `take` lần hai với cùng `IoId` trả `None`; `len` bằng số mục còn chờ.
- **Bất biến liên quan:** INV-10, INV-11, INV-17.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-3.1.

### T-3.3 PUT và DELETE nhóm bền

- **Mục tiêu:** Lệnh bền đi hết đường: nối, commit, cài đặt, trả lời.
- **Đọc trước:** `architecture.md` mục 4.1, 4.2, 6.2, 6.3, 7.2, 8.1, 9.3, 9.4, 9.5, 10.3, 13.3 (bước 1 và 2), 15, 19; `sim.md` mục 6.4, 6.7; `invariants.md` INV-11, INV-16, INV-17, INV-18.
- **Chạm file:** `crates/emberkv-core/src/ops.rs`, `crates/emberkv-core/src/shard.rs`, `crates/emberkv-core/src/sched.rs`, `crates/emberkv-core/src/ram.rs`, `crates/emberkv-core/src/check.rs`, `crates/emberkv-core/src/stats.rs`.
- **Hợp đồng:**
  - Khi `ram_only = false`, `Shard` giữ một `IoTable` và một `D0Log`. `tick` bơm commit ở bước 1 của `architecture.md` mục 15. `handle` tra `IoTable` để chuyển `WriteDone` và `SyncDone` của commit về `D0Log`. `WriteDone` hoặc `SyncDone` mang lỗi: phát `Fatal`.
  - Bảng thao tác đang chờ là slab, với enum `Pending` và `Verify` đúng như `architecture.md` mục 9.5. Bảng I/O đang chờ là `IoTable` của T-3.2.
  - Ngưỡng nhận lệnh, xét khi lệnh bắt đầu chạy, trước khi giữ khoá, nối bản ghi và cấp LSN (`architecture.md` mục 9.3 bước 1): PUT bền nhận `ERR_FULL` khi số segment SSD rỗi không lớn hơn `RESERVE_PUT`; DELETE bền nhận `ERR_FULL` khi số rỗi không lớn hơn `RESERVE_DELETE`.
  - Sau đó: giữ khoá, nối bản ghi bằng `D0Log::append`. `append` trả `None` thì lệnh nhận `ERR_FULL` và khoá được nhả; không LSN nào bị cấp.
  - PUT và DELETE bền giữ khoá theo key từ lúc bắt đầu chạy cho tới khi trả lời.
  - Lệnh khác trên cùng khoá, kể cả GET, xếp hàng (`Pending::Queued`) và chạy lại từ đầu khi khoá nhả. Khoá gồm cả nhóm (`architecture.md` mục 6.3), nên lệnh nhóm cache không bao giờ chờ lệnh nhóm bền.
  - Thao tác xếp hàng giữ `Time` lúc nó tới. `expire_at` luôn tính từ thời gian của kho lúc request tới shard, không phải lúc nó được chạy lại.
  - Bước xác minh ở chặng này luôn xong ngay, vì mọi ứng viên bền đều có ảnh trong RAM.
  - Ô nhóm bền chỉ được tạo hoặc đổi ở bước cài đặt, sau khi LSN của bản ghi không lớn hơn `durable_lsn`. Bước cài đặt đặt `freq` của ô bằng 0. Mốc cài đặt (`architecture.md` mục 9.3 bước 5) có từ chặng 6.
  - DELETE bền được nhận thì trả `OK` dù key có tồn tại hay không.
  - GET nhóm bền chạy như GET nhóm cache trong RAM.
  - `ConnClosed` không huỷ thao tác đang chờ; chỉ bỏ `Reply`.
  - Bản ghi bền có TTL: hết hạn thì coi như đã xoá; ô bị gỡ khi gặp.
  - Segment D0 đã đóng và đã bền hết: ảnh chuyển sang `Frozen` và vào cuối hàng vùng mới (`architecture.md` mục 10.3). Ở chặng này bộ đẩy bỏ qua ảnh D0 trong hàng vùng mới, và coi một hàng chỉ còn ảnh D0 là rỗng khi chọn hàng để đẩy.
  - `Shutdown`: sang `Draining`, chờ mọi thao tác đang chờ và commit cuối (`architecture.md` mục 13.3 bước 1 và 2) rồi phát `Stopped`; các bước 3 đến 5 thuộc chặng 6. Request đã tới trước `Shutdown`, kể cả đang xếp hàng sau khoá, được làm xong. Chỉ request tới sau khi shard đã `Draining` mới nhận `ERR_SHUTTING_DOWN`.
  - `check_invariants` thêm INV-11, INV-16, INV-17, INV-18, theo phát biểu ở `invariants.md`. INV-17 và INV-18 dùng `DiskView::is_stable`. INV-16 đòi mọi segment SSD đang dùng có `free_at_alloc > reserve_at_alloc`. Ở chặng này chưa có mốc cài đặt, nên vế `ckpt_lsn <= install_mark <= durable_lsn < next_lsn` của INV-11 rút lại còn `durable_lsn < next_lsn`.
  - `Stats` thêm các trường ghi "Từ chặng 3" trong bảng ở `architecture.md` mục 19, trừ `ssd_bytes_ckpt` và `recover_replayed` (T-3.4).
  - Test của việc này là unit test trong `emberkv-core`: chúng tự đưa `WriteDone` và `SyncDone` vào `handle`. Chúng dựng một shard `Ready` có D0 rỗng bằng một hàm trợ giúp `#[cfg(test)]` trong `shard.rs`, vì đường khởi động từ đĩa thuộc T-3.4.
- **Nghiệm thu:**
  1. PUT bền không có `Reply` trước `SyncDone`; có đúng một `Reply` `OK` sau đó.
  2. GET tới giữa lúc PUT cùng key đang chờ: `Reply` của GET tới sau `Reply` của PUT và mang value mới.
  3. Hai PUT cùng key tới liền nhau: cả hai `OK`; GET sau đó trả value của lệnh sau; chỉ còn một ô cho key.
  4. Ba PUT khác key trong cùng một lần `handle` dồn: chung một lô commit D0.
  5. DELETE bền: sau `OK`, GET trả `NOT_FOUND`; trong D0 có một bản ghi xoá.
  6. DELETE key không tồn tại: trả `OK`, và vẫn có bản ghi xoá trong D0.
  7. PUT nhóm cache và PUT nhóm bền cùng chuỗi key: hai GET trả hai value khác nhau.
  8. Kết nối đóng khi PUT bền đang chờ: không có `Reply`; GET từ kết nối khác sau đó thấy value mới.
  9. Số segment SSD rỗi không lớn hơn `RESERVE_PUT`: PUT bền nhận `ERR_FULL` ngay, không bản ghi nào được nối và LSN kế tiếp không đổi; DELETE bền vẫn được nhận và trả `OK`. Số rỗi không lớn hơn `RESERVE_DELETE`: DELETE bền cũng nhận `ERR_FULL`. Mỗi lần như vậy `full_ssd` tăng 1. Sau mỗi `ERR_FULL`, khoá được nhả và lệnh kế tiếp trên key đó chạy được.
  10. PUT bền với `ttl_s = 5`: sau 5 giây GET trả `NOT_FOUND`.
  11. RAM hết chỗ cho ảnh D0: PUT bền cần mở segment mới nhận `ERR_FULL`; LSN kế tiếp không đổi; khoá được nhả.
  12. PUT bền K đang chờ `SyncDone`. PUT bền thứ hai trên K với `ttl_s = 10` tới lúc `wall_s = 1000` và xếp hàng. Đồng hồ nhảy 100 giây rồi `SyncDone` về: bản ghi của lệnh thứ hai có `expire_at = 1010`, và GET lúc 1101 trả `NOT_FOUND`.
  13. `Shutdown` tới khi một PUT bền đang chờ `SyncDone` và một GET cùng key đang xếp hàng sau nó: cả hai vẫn được trả lời đúng sau `SyncDone`; request tới sau `Shutdown` nhận `ERR_SHUTTING_DOWN`; rồi shard phát `Stopped` đúng một lần và `phase()` trả `Stopped`.
  14. `WriteDone` mang lỗi: `Fatal`. `SyncDone` mang lỗi: `Fatal`.
  15. Ghi cho tới khi một segment D0 đóng và bền hết: ảnh của nó nằm trong hàng vùng mới. Ghi tiếp nhóm cache cho tràn RAM: bộ đẩy không bao giờ bỏ ảnh D0, và GET key bền trong segment đó vẫn trả đúng value.
  16. `STATS` có đủ các tên ghi "Từ chặng 3" thuộc việc này, theo đúng thứ tự bảng. Sau một PUT bền được xác nhận: `put_durable`, `commits`, `commit_records` mỗi cái bằng 1, và `ssd_bytes_d0` bằng độ dài của `Write` đã nộp.
- **Bất biến liên quan:** INV-3, INV-6, INV-8, INV-11, INV-16, INV-17, INV-18, INV-22, INV-23.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-3.2.

### T-3.4 Khởi động và chạy lại D0

- **Mục tiêu:** Mở một kho đã có dữ liệu và dựng lại chỉ mục nhóm bền.
- **Đọc trước:** `architecture.md` mục 4.1, 4.2, 7.3, 13.1, 13.2, 13.5, 18; `formats.md` mục 7.4, 7.5, 7.6, 8.1.
- **Chạm file:** `crates/emberkv-core/src/recover.rs`, `crates/emberkv-core/src/shard.rs`, `crates/emberkv-core/src/commit.rs`, `crates/emberkv-core/src/segtab.rs`, `crates/emberkv-core/src/ops.rs`, `crates/emberkv-core/src/io.rs`, `crates/emberkv-core/src/check.rs`, `crates/emberkv-core/src/stats.rs`, `crates/emberkv-sim/tests/stage3_recover.rs`.
- **Hợp đồng:** trình tự mở một kho có file.
  1. `Shard::open` với `ram_only = false`: `ram_segs` nhỏ hơn `RAM_SEGS_MIN_SSD` thì phát `Fatal`. Ngược lại vào `Booting` và phát hai `Read` cho hai superblock.
  2. Chọn superblock bằng `pick_superblock`. Không có bản hợp lệ: `Fatal`. `shard_id` của nó khác `cfg.shard_id`: `Fatal`. Lõi lấy `nshards`, `hash_seed`, `nbuckets`, `ssd_segs` từ superblock, rồi dựng `Index::new(nbuckets)` và `SegTab::new(cfg.ram_segs, ssd_segs, store_id)`. `store_id` ở đây là 8 byte đầu của `Superblock::store_id`, đọc little-endian.
  3. Chạy lại D0 theo đúng luật ở `formats.md` mục 7.6. Ở chặng này không có checkpoint: điểm chạy lại là offset 64 của `d0_first_seg`, `chain_seq` mong đợi là 1, LSN mong đợi đầu tiên là 1, và `prev_epoch` ban đầu là 0. Mỗi segment của chuỗi được đọc bằng một `Read` 1 MiB. Luật đó quyết định bản ghi nào được nhận, khi nào nhảy tới đầu khối kế, và việc luôn xét `next_seg` khi hết một segment. Không có chặn trên cho `epoch` của bản ghi.
  4. Mỗi bản ghi được nhận được áp dụng theo thứ tự, như bước xác minh và cài đặt của PUT hoặc DELETE bền nhưng không commit và không trả lời ai (`architecture.md` mục 13.2): PUT thì thay hoặc chèn ô; bản ghi xoá thì gỡ ô; bản ghi đã hết hạn thì chỉ gỡ bản cũ.
  5. Mỗi segment D0 đọc lên được giữ làm ảnh.
  6. Đuôi D0 khi có ít nhất một bản ghi được nhận: gọi `e` là vị trí kết thúc của bản ghi được nhận cuối cùng, trong segment `S`. Đuôi là `round_up(e, BLOCK)`, tức chính `e` nếu `e` đã là bội của `BLOCK`. `S` thành `Open` với `fill = flushed = durable = đuôi`. Segment đặt trước là `next_seg` trong phần đầu của `S`; nội dung đang có trên đĩa của segment đó bị bỏ qua và sẽ bị ghi đè. Mọi byte của ảnh `S` từ `e` tới hết segment được đặt về 0, để phần đệm của các commit sau không mang byte cũ còn sót trên đĩa. Nếu đuôi bằng `SEG_SIZE` thì `S` thành `Sealed`, và đuôi là offset 64 của segment đặt trước; segment này được mở mới ở lần nối đầu tiên với `chain_seq` kế tiếp.
  7. Đuôi D0 khi không bản ghi nào được nhận: đuôi là điểm chạy lại. Phần đầu của `d0_first_seg` hợp lệ với `chain_seq = 1` thì giữ nguyên phần đầu và `next_seg` của nó: segment thành `Open` với `fill = 64`, `flushed = 0`, ảnh của nó được đặt về 0 từ offset 64 trở đi, và segment `next_seg` thành `Reserved`. Phần đầu không hợp lệ thì segment thành `Reserved` và được mở mới ở lần nối đầu tiên với `chain_seq = 1`. Cả hai trường hợp, khối 0 của segment xuống đĩa cùng commit đầu tiên.
  8. `next_lsn` bằng LSN được nhận cuối cộng 1, hoặc 1 nếu không bản ghi nào được nhận. Bộ đếm `seg_seq` kế tiếp bằng giá trị lớn nhất giữa 1 và `seg_seq` lớn nhất gặp trong mọi phần đầu segment đã đọc cộng 1.
  9. Dựng lại bảng segment theo `architecture.md` mục 13.5: các segment D0 đã đi qua là `Sealed`; segment chứa đuôi là `Open`; segment đặt trước của nó là `Reserved` cho D0. Mọi segment SSD không thuộc chuỗi D0 và không phải segment đặt trước của nó là `Free`, kèm `Trim`; các dải liền nhau theo `seg_id` tăng dần được gộp thành một `Trim`. Segment dựng lại lúc mở kho có `bad = false`, `reserve_at_alloc = 0`, `free_at_alloc = NONE_U32`.
  10. Epoch của lần chạy mới bằng `max(epoch trong superblock được chọn, epoch lớn nhất gặp khi chạy lại) + 1`. "Gặp" tính mọi phần đầu segment hợp lệ và mọi bản ghi hợp lệ đã đọc, kể cả bản ghi không được nhận. Lõi gọi `SegTab::set_epoch` với giá trị này và dựng `D0Log` bằng `D0Log::resume`, hoặc bằng `D0Log::new` khi `d0_first_seg` chưa có phần đầu hợp lệ.
  11. Ghi superblock mới tại `superblock_offset(sb_seq)`, với `sb_seq` tăng 1, `epoch` mới, `clean = 0`, `wall_floor` cập nhật. `Sync` chỉ được phát sau khi `WriteDone` của superblock về. Chỉ sau `SyncDone` của nó shard mới sang `Ready`.

  Các quy tắc đi kèm:
  - Trong `Booting`, mọi `Request` nhận `ERR_NOT_READY`, và `phase()` trả `Booting`.
  - `Shutdown` tới khi đang `Booting`: ghi nhớ, và chuyển sang `Draining` ngay khi tới `Ready`.
  - Mọi lần đọc lúc khởi động theo quy tắc đọc lại một lần ở `architecture.md` mục 18: kết quả hỏng (superblock, phần đầu segment hoặc bản ghi không hợp lệ) hoặc `ReadDone` mang lỗi thì đọc lại đúng một lần rồi mới kết luận. Sau lần đọc lại: superblock vẫn hỏng thì dùng bản còn lại, cả hai hỏng thì `Fatal`; `ReadDone` của một segment D0 vẫn mang lỗi thì `Fatal`; bản ghi vẫn không hợp lệ thì xử lý theo `formats.md` mục 7.6.
  - `WriteDone` hoặc `SyncDone` của superblock mang lỗi: `Fatal`.
  - Việc này thêm các biến thể `BootRead`, `SbWrite`, `SbSync` của `IoPurpose`, và hai bộ đếm `ssd_bytes_ckpt` (byte superblock đã nộp), `recover_replayed`.
- **Nghiệm thu:** các test nằm ở `crates/emberkv-sim/tests/stage3_recover.rs`, dùng `Harness`.
  1. Kho vừa tạo: mở lên sang `Ready` với chỉ mục rỗng. Superblock mới có `sb_seq = 3`, `epoch = 1`, `clean = 0`. Lệnh bền đầu tiên nhận LSN 1, và bản ghi của nó mang `epoch = 1`.
  2. Ghi 1 000 key bền, dừng đột ngột sau lần `SyncDone` cuối, mở lại: đủ 1 000 key, đúng value.
  3. Có PUT rồi DELETE cùng key trước khi dừng: sau khi mở lại, GET trả `NOT_FOUND`.
  4. Lô cuối chưa được sync và bị mất: các key của lô đó có trạng thái của lần ghi trước; không có `Fatal`.
  5. Lô cuối bị rách ở giữa một bản ghi: bản ghi rách không được nhận; lệnh ghi mới sau đó bắt đầu ở đầu khối kế tiếp sau bản ghi được nhận cuối, với LSN nối tiếp.
  6. Sau khi mở lại rồi ghi tiếp và mở lại lần nữa: mọi dữ liệu của cả hai lần chạy đều còn.
  7. Chuỗi D0 dài hơn một segment được chạy lại đủ.
  8. Request tới trong lúc `Booting` nhận `ERR_NOT_READY`.
  9. Cả hai superblock hỏng: `Fatal`.
  10. Lô cuối rách giữa một bản ghi; mở lại; ghi tiếp và được xác nhận; crash; mở lại: dữ liệu của cả hai lần chạy còn đủ.
  11. Lô vắt qua hai segment, lần ghi vào segment trước mất, lần ghi vào segment sau được áp; mở lại; ghi đúng số bản ghi đã mất và được xác nhận; crash; mở lại: bản ghi cũ ở segment sau không được nhận, value mới còn.
  12. Segment D0 đóng khi còn khối cuối chưa ghi, khối đó chứa byte rác: chuỗi vẫn đi tiếp sang segment kế.
  13. Bản ghi kết thúc đúng ở bội của `BLOCK`; mở lại; ghi tiếp; crash; mở lại: đủ dữ liệu.
  14. Bản ghi được nhận cuối nằm ở khối cuối của một segment: sau khi mở lại, segment đó là `Sealed`; lệnh bền kế tiếp mở segment đặt trước của nó và ghi ở offset 64; crash rồi mở lại: đủ dữ liệu.
  15. Superblock A bị làm hỏng bằng `SimDisk::poke`: `Read` tại offset 0 được phát đúng hai lần (lần đầu và một lần đọc lại), rồi kho mở bằng bản B.
  16. Khi superblock mới nhất còn nguyên, `epoch` ghi ở mỗi lần mở kho bằng `epoch` cũ cộng 1 (nghiệm thu 17 là trường hợp còn lại). Ngay khi `phase()` trả `Ready`, vùng của superblock đó đã bền (`is_stable`). Bản ghi ghi sau đó mang epoch mới.
  17. Sau một lần chạy đã ghi bản ghi với epoch `e + 1`, làm hỏng superblock mới nhất bằng `poke`: lần mở kế chọn bản cũ (epoch `e`), vẫn nhận các bản ghi mang `e + 1`, và ghi superblock mới với epoch `e + 2`.
  18. Bảng segment sau khôi phục: các segment D0 đã đi qua là `Sealed`, segment chứa đuôi là `Open`, segment đặt trước của nó là `Reserved`, mọi segment SSD khác là `Free`. Các segment `Free` nhận `Trim`, mỗi dải liền nhau một hành động. Mọi segment dựng lại có `bad = false`, `reserve_at_alloc = 0`, `free_at_alloc = NONE_U32`.
  19. Trong `action_log`, `Sync` của superblock đứng sau lần `step` đã hoàn tất `Write` của nó, và không `Reply` nào khác `ERR_NOT_READY` xuất hiện trước khi `Sync` đó hoàn tất.
  20. Sau khôi phục, segment mở kế tiếp (RAM hoặc SSD) có `seg_seq` lớn hơn mọi `seg_seq` trong các phần đầu đã đọc.
  21. `Shutdown` tới khi đang `Booting`: shard mở xong, sang `Draining` ngay khi tới `Ready`, rồi phát `Stopped`.
  22. Sau mỗi kịch bản trên, `check_invariants` qua, với `SimDisk` của `Harness` làm `DiskView`.
  23. `STATS` có `ssd_bytes_ckpt` và `recover_replayed` ở đúng vị trí trong bảng. Sau nghiệm thu 2, `recover_replayed` bằng 1 000.
  24. `Shard::open` với `ram_only = false` và `ram_segs = RAM_SEGS_MIN_SSD - 1` phát `Fatal`.
  25. Lô cuối dài nhiều khối bị rách lỗ chỗ, để lại byte cũ khác 0 sau đuôi. Mở lại, ghi một lệnh bền và để nó được xác nhận: đọc khối của lệnh đó trên đĩa giả, mọi byte từ cuối bản ghi tới hết khối đều bằng 0.
- **Bất biến liên quan:** INV-1, INV-6, INV-10, INV-11, INV-16, INV-19, INV-23.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-3.3.

### T-3.5 Crash trong bộ mô phỏng

- **Mục tiêu:** Bộ mô phỏng gây crash trên shard thật ở mọi thời điểm và kiểm lời hứa của nhóm bền.
- **Đọc trước:** `sim.md` mục 2, 3, 4, 6.2, 6.4, 6.7, 7, 8, 10; `invariants.md` nhóm C; `docs/stages/stage-1.md` T-1.9.
- **Chạm file:** `crates/emberkv-sim/src/disk.rs`, `crates/emberkv-sim/src/runner.rs`, `crates/emberkv-sim/src/scenario.rs`, `crates/emberkv-sim/src/workload.rs`, `crates/emberkv-sim/tests/stage3_runner.rs`, `crates/emberkv-sim/mutants/T-3.5-a.patch` đến `T-3.5-f.patch`.
- **Hợp đồng:**
  - Việc gây crash và mở lại trong `Runner` đã có từ T-1.9. Việc này mở rộng nó cho shard thật có file:
    - `run_seed` dựng `Shard` cho kịch bản `durable-basic`. Trước lần mở đầu tiên, nó thực hiện các hành động của `format` trên `SimDisk`, chờ từng hành động hoàn tất. Hàm mở máy gọi `Shard::open` với `ram_only = false`.
    - Sau mỗi lần mở lại, ngay khi `phase()` trả `Ready` và trước khi GET mọi key, `Runner` gọi `Checker::check_now`.
    - Máy phát `Fatal` trong lúc mở lại sau một lần crash (từ lúc mở máy tới khi `Ready`): lần chạy trượt với ID `INV-19`, không phải nhãn `FATAL`. Kho phải mở lại được từ những gì đã bền.
    - Phép kiểm superblock của INV-19 (`sim.md` mục 3): trước mỗi crash và sau mỗi `SyncDone`, `Runner` giải mã hai superblock trên phần đã bền và đòi ít nhất một bản hợp lệ. Một bản được tính khi cả 4096 byte của nó đã bền (`is_stable`) và nó giải mã đúng. Phép kiểm bắt đầu khi hai superblock của `format` đã bền.
  - INV-10 do `SimDisk` tự kiểm (`sim.md` mục 3). `Runner` không đánh dấu vùng nào.
  - `SimDisk` thêm `pub fn trim_noop(&mut self, offset: u64, len: u64)`: chỉ gỡ dấu INV-10 của vùng, giữ nguyên nội dung và danh sách lần ghi chưa bền. `Runner` gọi nó thay cho `trim` theo xác suất của kịch bản (`sim.md` mục 4). Từ `durable-basic` trở đi, mọi kịch bản có đĩa đều bật lỗi này.
  - Kịch bản `durable-basic`:
    - máy là `Shard` có file, với `shard_id = 0`, `nshards = 1`, `ram_segs = 32`, 256 segment SSD, `nbuckets = 64`, và `hash_seed` cố định của bảng key ép trùng tag ở `crates/emberkv-sim/src/workload.rs`;
    - 50% lệnh nhóm bền, 50% lệnh nhóm cache; có DELETE ở cả hai nhóm;
    - value phần lớn từ 2 đến 8 KiB, để segment D0 quay vòng thường xuyên;
    - mỗi lần chạy có 1 đến 5 lần crash; `CrashProfile` có cả mất lần ghi, rách phần đầu, rách lỗ chỗ và áp trọn;
    - chế độ ép lô vắt: khi một lô commit có `Write` vào hai segment khác nhau, `Runner` gây crash trước khi `SyncDone` của lô đó về, theo xác suất của kịch bản;
    - chế độ crash đôi: sau một lần crash do chế độ ép lô vắt, với xác suất từ một nửa trở lên, workload chỉ gửi từ 1 đến 8 lệnh bền, chờ chúng được xác nhận, rồi `Runner` crash lần nữa. Bản ghi cũ còn sót chỉ có LSN đúng bằng LSN mong đợi trong tình huống này, nên không có chế độ này thì lỗi cấy `T-3.5-f` gần như không bao giờ bị bắt;
    - các tham số còn lại như `cache-ram`: số key, TTL, đồng hồ nhảy, ép trùng tag, đóng và mở kết nối, lệnh cố ý sai;
    - số bước mỗi seed được chọn sao cho chuỗi D0 dài từ ba segment trở lên mà RAM không hết chỗ cho ảnh D0.
  - Việc này đổi `DEFAULT_SCENARIO` trong `crates/emberkv-sim/src/scenario.rs` thành `durable-basic`, trong cùng commit.
  - Sáu lỗi cấy (`sim.md` mục 10), mỗi lỗi một file vá `crates/emberkv-sim/mutants/T-3.5-<chữ>.patch`, với ba dòng đầu `# scenario: durable-basic`, `# seeds: 1000`, và dòng `# expect:` theo bảng:

| File vá | Lỗi cấy vào lõi | `# expect:` |
|---|---|---|
| `T-3.5-a.patch` | Trả `OK` ngay sau `WriteDone`, trước `SyncDone` | `INV-17, INV-1` |
| `T-3.5-b.patch` | Commit ghi lại khối cuối của lô trước thay vì bắt đầu khối mới | `INV-10` |
| `T-3.5-c.patch` | Khi chạy lại, sau một bản ghi không được nhận ở giữa khối, đọc tiếp tại `p + total_len` đọc được thay vì nhảy tới đầu khối kế | `INV-1, INV-6, INV-11, INV-19` (D-25 thấy trước: lần chạy lại nhảy qua các lô đã bền, và lần mở sau thấy chúng ở phía sau) |
| `T-3.5-d.patch` | Cài đặt ô trước khi commit xong | `INV-18` |
| `T-3.5-e.patch` | Bỏ kiểm LSN liên tiếp khi chạy lại | `INV-11` |
| `T-3.5-f.patch` | Chạy lại bỏ kiểm `epoch` | `INV-11, INV-1, INV-6` |

- **Nghiệm thu:**
  1. `emberkv-sim --seeds 0..5000 --scenario durable-basic` in dòng cuối `PASS 5000`.
  2. `scripts/mutants.sh T-3.5` in `MUTANTS OK 6/6`.
  3. `scripts/sim.sh quick` in `SIM OK` với `DEFAULT_SCENARIO` mới: 200 seed `durable-basic`, mỗi seed chạy hai lần cho cùng `digest`, kể cả qua các lần crash.
  4. Một máy giả ghi đè cả hai superblock bằng byte rác rồi `Sync`: lần chạy trượt với `INV-19`.
  5. Một máy giả phát `Fatal` khi được mở lại sau crash: dòng `FAIL` có `inv=INV-19`. Máy giả phát `Fatal` giữa lúc chạy bình thường: nhãn vẫn là `FATAL`.
  6. `trim_noop` trên một vùng đã ghi và đã bền: `read` vẫn thấy dữ liệu cũ, và `submit_write` vào vùng đó được nhận.
  7. Một máy giả đếm số lần `check_invariants` bị gọi: sau mỗi lần mở lại có một lần gọi ngay khi nó sang `Ready`, trước GET đầu tiên của lượt quan sát.
- **Bất biến liên quan:** INV-1, 4, 6, 10, 11, 13, 17, 18, 19.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-3.4.

### T-3.6 Hai nhóm cùng chạy

- **Mục tiêu:** Chắc rằng hai nhóm không lẫn vào nhau, và nhóm cache về rỗng sau crash.
- **Đọc trước:** `design.md` mục 2; `architecture.md` mục 6.3, 13.2 bước 1.
- **Chạm file:** `crates/emberkv-core/src/recover.rs`, `crates/emberkv-sim/tests/stage3_groups.rs`.
- **Hợp đồng:**
  - Sau khi mở lại, không còn ô nhóm cache nào và mọi segment `RAM_NEW`, `RAM_HOT` đều chưa được cấp.
  - Khoá theo key gồm cả nhóm, nên lệnh nhóm cache không bao giờ chờ lệnh nhóm bền, kể cả khi hai lệnh có cùng chuỗi key.
- **Nghiệm thu:** các test nằm ở `crates/emberkv-sim/tests/stage3_groups.rs`, dùng `Harness`.
  1. Ghi lẫn hai nhóm, crash, mở lại: mọi key cache `NOT_FOUND`; mọi key bền đã xác nhận còn nguyên.
  2. Key cache và key bền trùng (bucket, tag) nhưng khác nhóm: lệnh trên nhóm này không gỡ ô của nhóm kia.
  3. PUT cache dồn dập trong lúc commit bền đang chạy: không lệnh cache nào phải chờ commit, kể cả lệnh cache có cùng chuỗi key với một lệnh bền đang chờ.
- **Bất biến liên quan:** INV-2, INV-4.
- **Review:** không cần.
- **Phụ thuộc:** T-3.5.

## Cổng chặng

- `scripts/check.sh` in `CHECK OK`.
- `scripts/sim.sh full` chạy mọi dòng `sim-full` dưới đây và in `SIM OK` kèm tổng số seed.
- sim-full: 100000 durable-basic
- sim-full: 20000 cache-ram
- `scripts/mutants.sh T-3.5` in `MUTANTS OK 6/6`.
- Review T-3.1, T-3.2, T-3.3, T-3.4, T-3.5 đạt.

## Rủi ro và điều cần người quyết

- **Đây là chặng dễ sinh lỗi mất dữ liệu nhất.** Khi đóng chặng, người nên đọc `commit.rs` và `recover.rs`, và dùng prompt P8 cho "đường ghi nhóm bền" và "khôi phục sau crash".
- **Lỗi cấy khó bắt.** Trong một mô hình thử của riêng phần log, việc bỏ kiểm `epoch` chỉ lộ ra ở khoảng 1 đến 2 phần trăm số seed, và chỉ khi có chế độ crash đôi. Nếu `scripts/mutants.sh T-3.5` không bắt được một lỗi thì tăng xác suất của hai chế độ ép lô vắt và crash đôi, không tăng số seed và không bỏ lỗi cấy.
- **Lãng phí chỗ do đệm.** Mỗi commit đệm tới hết khối. Với tải nhẹ, phần lớn D0 là byte đệm. Đây là cái giá đã chấp nhận; bộ dọn ở chặng 7 thu lại.
- **Ảnh D0 chiếm RAM.** Giới hạn tạm của chặng này. Đừng tối ưu; chặng 4 gỡ nó.
