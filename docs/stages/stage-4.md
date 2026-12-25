# Chặng 4: Đường đọc SSD và đĩa thật

Trạng thái spec: ĐÃ DUYỆT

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

Bảy việc. T-4.1, T-4.2, T-4.3, T-4.4 làm lần lượt; T-4.5, T-4.6, T-4.7 làm lần lượt và chạy song song được với nhóm đầu. Quy ước chung của chặng này:

- Quy ước về `pub`, về derive và về tiêu chí chạy bằng lệnh giống chặng 2 (`docs/stages/stage-2.md`, đầu mục "Việc"). Hàm chỉ dùng trong lõi thì là `pub(crate)`; hợp đồng ghi rõ chỗ đó.
- Unit test của lõi dùng `D0Rig` (`shard.rs`, module `testkit`) và nằm trong file nguồn. Test cần đĩa giả đặt ở `crates/emberkv-sim/tests/stage4_*.rs` và dùng `Harness`.
- Việc nào thêm bộ đếm thì sửa cả ba chỗ trong `stats.rs`: danh sách `stats_fields!`, mảng `NAMES` của test, test in ra văn bản; và test liệt kê tên ở `ops.rs`. Thứ tự là thứ tự bảng ở `architecture.md` mục 19. Bộ đếm tăng ở đúng một nơi: chỗ phát `Read` hoặc chỗ kết luận về một lần đọc.
- Bộ đếm `ssd_reads_get`, `ssd_reads_verify` và `recover_verify_reads` đếm mọi `Read` đã phát, kể cả lần đọc lại. `read_retries` đếm riêng các lần đọc lại. `ssd_reads_bg` được thêm ở T-4.2 và bằng 0 tới chặng 5.
- Lõi không giới hạn số `Read` đang bay: `OpTable` và `IoTable` là slab lớn dần. Giới hạn thật là `CONN_PENDING_MAX` cho mỗi kết nối, `REPLAY_READS_MAX` khi chạy lại, và hàng đợi của `Driver` (T-4.5). Không có mã lỗi nào cho "bảng đầy".
- Hai quy tắc của `ReadDone` áp cho mọi loại đọc: `IoId` lạ thì bỏ qua (như hiện nay); bộ đệm có độ dài khác độ dài đã yêu cầu được coi là bản ghi hỏng, không đọc quá cuối bộ đệm và không hoảng loạn.
- Sau `Fatal` (`Phase::Stopped`) mọi sự kiện bị bỏ qua, kể cả `ReadDone` còn đang bay. Lúc `Draining`, thao tác đang chờ `Read` vẫn nằm trong `ops`, nên `Stopped` chỉ phát sau khi chúng xong.
- Hai giới hạn tạm của chặng 3 được gỡ, nên các test khẳng định giới hạn đó phải viết lại trong chính việc gỡ nó. Tên của chúng ghi ở từng việc. Không xoá test nào khác.
- File vá của `T-2.6-*` và `T-3.5-*` không còn áp được sau khi mã đổi thì được làm mới, giữ nguyên ý của lỗi cấy (`sim.md` mục 10).

### T-4.1 GET nguội

- **Mục tiêu:** GET một key có bản ghi chỉ nằm trên SSD.
- **Đọc trước:** `architecture.md` mục 6.3, 9.1 (bước 4 đến 9), 9.5, 18.
- **Chạm file:** `crates/emberkv-core/src/ops.rs`, `shard.rs` (gồm `testkit`), `io.rs`, `segtab.rs`, `check.rs`, `stats.rs`, và `ram.rs` nếu tách hàm gỡ ô (đều trong `crates/emberkv-core/src/`); `crates/emberkv-sim/tests/stage4_get.rs`.
- **Hợp đồng:**

```rust
// io.rs
pub enum IoPurpose { /* như cũ */ GetRead { op: OpId } }              // ứng viên và "đã đọc lại" nằm ở Pending::GetCold

// segtab.rs
/// Vùng file phải đọc cho một bản ghi: (offset, độ dài) = (ssd_offset(seg, off / BLOCK * BLOCK), (span + 1) * BLOCK).
pub(crate) fn cold_range(addr: Addr, span: u8) -> (u64, u32);
/// Bản ghi ở `addr` trong bộ đệm đọc bằng `cold_range`. Mọi độ dài và nội dung của `buf` đều hợp lệ làm đầu vào.
pub(crate) fn decode_cold<'a>(buf: &'a [u8], addr: Addr, crc: &RecordCrc) -> Result<RecordRef<'a>, RecordError>;
impl SegTab {
    /// Bỏ ảnh của một segment SSD: `ram_used` giảm 1, bộ đệm về kho dự phòng, mọi trường khác giữ nguyên.
    /// `false`, không đổi gì, khi segment không phải SSD, không có ảnh, hoặc không phải `Sealed` với `durable >= fill`.
    pub(crate) fn drop_image(&mut self, seg: SegId) -> bool;
}

// ops.rs
enum Candidate { Same { expire_at: u32 }, Other, Cold, Damaged }
impl Shard {
    fn get(&mut self, h: KeyHash, req: Request, now: Time, out: &mut Vec<Action>);  // trả lời ngay, hoặc để lại GetCold
    pub(crate) fn get_read_done(&mut self, op: OpId, result: Result<AlignedBuf, IoError>, now: Time, out: &mut Vec<Action>);
}
```

  - `decode_cold` gọi `record::decode` từ byte `off % BLOCK` của bộ đệm, với `max_len = min(SEG_SIZE - off, buf.len() - off % BLOCK)`. Bộ đệm ngắn hơn `off % BLOCK` là `TooShort`.
  - `Candidate::Cold`: shard có file và segment không có ảnh. `Candidate::Damaged`: bản ghi **nhóm bền trong ảnh của một segment SSD** không giải mã được. Theo `architecture.md` mục 18 (dòng "ảnh dựng từ SSD"), nó như một ứng viên nguội vẫn hỏng sau khi đã đọc lại, và không phát `Read`. Ảnh `RAM_NEW` và `RAM_HOT` không giải mã được vẫn là `Other`.
  - Chạy lần đầu (trong `submit_request` hoặc khi tới lượt trong hàng của khoá): tăng `get_durable` hoặc `get_cache` đúng một lần, ở đây. Duyệt mọi ứng viên trong RAM trước (`architecture.md` mục 9.1 bước 2). Khớp thì trả lời ngay như chặng 3, không giữ khoá. Gặp `Damaged` thì tăng `err_corrupt` và nhớ `bad_seen`. Không khớp và không có ứng viên nguội: `bad_seen` thì `ERR_CORRUPT`, ngược lại `NOT_FOUND`.
  - Còn ứng viên nguội: giữ khoá, thêm `Pending::GetCold { cur, reread: false, bad_seen, … }`, cấp `IoId` với `GetRead { op }`, phát `Read` cho ứng viên nguội **đầu tiên** theo thứ tự duyệt, tăng `ssd_reads_get`. Mỗi GET có tối đa một `Read` đang bay. Độ dài lấy từ `span` của ô.
  - `get_read_done`, theo thứ tự:
    1. Lỗi hoặc bản ghi không hợp lệ, `reread = false`: đặt `reread = true`, phát lại đúng `Read` đó, tăng `read_retries` và `ssd_reads_get`. Hết.
    2. Vẫn hỏng khi `reread = true`: tăng `err_read` (kết quả là lỗi) hoặc `err_corrupt` (dữ liệu không hợp lệ), không bao giờ cả hai. Giữ nguyên ô, đặt `bad_seen`. Sang bước 4.
    3. Hợp lệ và khớp cả nhóm lẫn key: xét hạn theo đồng hồ kho **lúc này**. Hết hạn thì gỡ ô, hạ `rec_live`, trả `NOT_FOUND` (`miss_durable`). Còn hạn thì `bump_freq`, tăng `hit_ssd_durable`, trả value. Kết thúc. Hợp lệ mà không khớp thì sang bước 4.
    4. Ứng viên kế tiếp: ứng viên nguội đầu tiên đứng sau ô có địa chỉ `cur`. Có thì đặt `cur`, `reread = false`, phát `Read`. Hết thì kết thúc với `ERR_CORRUPT` nếu `bad_seen` (không tăng `miss_durable`, không tăng bộ đếm trúng), ngược lại `NOT_FOUND` (`miss_durable`).
  - Kết thúc: gỡ thao tác khỏi `ops`, phát `Reply`, **rồi** `release_lock`, là hàm chạy hàng đợi. Lỗi của thao tác không bao giờ thành `Fatal`.
  - Khoá do GET giữ từ `Read` đầu tiên tới sau `Reply`. Nhờ đó ô có địa chỉ `cur` còn nguyên (INV-24): việc nền gặp bản ghi sống có khoá đang bị giữ thì để lại (`ram.rs` đã làm vậy).
  - Kết nối đóng: `forget_conn` đã đặt `conn = None`; thao tác chạy tới cùng, vẫn tăng `freq` và bộ đếm, chỉ bỏ `Reply`. `Shutdown`: chạy tới cùng và trả lời.
  - Bản sao nóng (`architecture.md` mục 9.1 bước 8) thuộc T-4.3. Ở việc này GET nguội chỉ tăng `freq`.
  - GET nhóm cache không bao giờ có ứng viên nguội ở chặng này. Mã viết theo `class` để chặng 5 chỉ thêm nhánh gỡ ô; nếu gặp thì xử lý như `Other`.
  - **`check.rs`** phải đọc được segment không có ảnh ngay từ việc này, vì `D0Rig` và `Harness` kiểm sau mỗi sự kiện:
    - `Found` sở hữu key (hoặc `Cow`), vì key có thể đến từ `DiskView::read_at`.
    - `check_slot`: ô của shard có file, segment `Sealed` không có ảnh, thì đọc `cold_range` qua `DiskView`. Bản nhanh kiểm phần đầu bản ghi, `home` và key; bản đầy đủ gọi `decode_cold`. Kho `ram_only`, hoặc segment `Open`, mà không có ảnh thì vẫn là lỗi INV-7. `span` của ô phải bằng `span_of(offset, total_len)`, sai là INV-7.
    - `check_chain`: segment không có ảnh thì đọc 64 byte đầu qua `DiskView` để kiểm `seg_id`, `chain_seq`, `next_seg`; tính liên tục của LSN lấy từ `SegMeta` (`first_lsn` nối tiếp segment trước, `rec_total = last_lsn - first_lsn + 1`). Không duyệt lại cả segment nguội: nội dung của nó không đổi nữa, và mọi bản ghi sống của nó đã được kiểm qua ô. Duyệt lại sẽ làm mỗi seed của `cold-read` chậm đi nhiều lần.
  - **`D0Rig`** thêm `Io::Read { io, offset, len }`, hoàn tất bằng dữ liệu của `MemDisk`; thêm cách hoàn tất một I/O chọn trước, và cách đưa một `ReadDone` tự dựng. Điều kiện của `Sync` đổi từ "không có I/O nào đang bay" thành "không có `Write` nào đang bay".
  - Test dựng ô nguội: ghi bền vài bản ghi tới khi segment được đóng và bền, rồi gọi `drop_image` và gỡ segment khỏi hàng vùng mới. Nghiệm thu 6: thêm bằng tay một bản sao nóng nhóm bền, key khác nhưng cùng (bucket, tag), vào một segment `RAM_HOT` đang ở đầu hàng, vì khoá gồm cả nhóm nên một bản ghi cache không dùng được.
  - Bộ đếm thêm ở việc này: `hit_ssd_durable`, `ssd_reads_get`, `read_retries`, `err_corrupt`, `err_read`.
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
- **Chạm file:** `crates/emberkv-core/src/ops.rs`, `recover.rs`, `shard.rs`, `io.rs`, `segtab.rs`, `check.rs`, `stats.rs`; `crates/emberkv-sim/tests/stage4_verify.rs`, `crates/emberkv-sim/tests/stage3_recover.rs`.
- **Hợp đồng:**

```rust
// io.rs
pub enum IoPurpose { /* … */ VerifyRead { op: OpId, addr: Addr, span: u8, reread: bool } }   // architecture.md mục 9.5

// ops.rs
pub enum Pending { /* … */
    Replay { probe: Probe, key: Vec<u8>, is_delete: bool, lsn: Lsn, new_addr: Addr, span: u8, verify: Verify },  // thêm span
}
impl Shard {
    /// Xét ứng viên của `probe` ngay bây giờ. Trả trạng thái xác minh và các ứng viên nguội phải đọc, theo thứ tự duyệt.
    /// Gỡ ngay các ô hỏng không được làm `found`. Không phát hành động nào.
    fn begin_verify(&mut self, probe: Probe, key: &[u8]) -> (Verify, Vec<(Addr, u8)>);
    fn submit_verify(&mut self, op: OpId, reads: &[(Addr, u8)], out: &mut Vec<Action>);
    pub(crate) fn verify_read_done(&mut self, op: OpId, addr: Addr, span: u8, reread: bool,
                                   result: Result<AlignedBuf, IoError>, now: Time, out: &mut Vec<Action>);
}
```

  - **Thứ tự mới của `start_durable`** (`architecture.md` mục 9.3): (1) ngưỡng SSD; (2) PUT mà không ứng viên nào trong RAM khớp thì kiểm `index_has_room`; (3) đẩy khẩn nếu cần segment RAM; (4) giữ khoá; (5) nối vào D0, không được thì nhả khoá và `ERR_FULL`; (6) `begin_verify`; (7) thêm `WriteDur`, thêm vào `committing`; (8) `submit_verify`. Bước 6 phải đứng sau bước 3: từ T-4.3 đẩy khẩn làm đổi địa chỉ của ô, và một `old` tìm trước đó sẽ cũ. Bước 2 là phép kiểm thận trọng: chỉ mục đầy và bản cũ nằm nguội thì lệnh vẫn nhận `ERR_FULL`, vì chưa biết bản cũ có thật hay không.
  - `Read` xác minh được phát trong cùng lần `handle` với việc nối, tức là trước hoặc cùng lúc với `Write` của commit (nghiệm thu 1).
  - `begin_verify`: một ứng viên trong RAM khớp key thì `Verify::Done { old }` và **không phát `Read` nào** (INV-8: mỗi key có tối đa một ô, nên ứng viên nguội không thể là key này). Không khớp: `found` là ứng viên `Damaged` đầu tiên (nếu có), mỗi `Damaged` tăng `err_corrupt`; `waiting` là số ứng viên nguội, bằng 0 thì `Done { old: found }`.
  - `verify_read_done`:
    1. Hỏng và `reread = false`: phát lại `Read` với `reread = true`, tăng `read_retries` và bộ đếm đọc. `waiting` không đổi. Hết.
    2. Hợp lệ, khớp key: `found` đang trống thì `found = addr`. `found` đã có thì nó chắc chắn là một ứng viên hỏng (theo INV-8): gỡ ô của nó ngay, rồi `found = addr`.
    3. Vẫn hỏng sau khi đọc lại: tăng `err_read` hoặc `err_corrupt`. `found` trống thì `found = addr`; ngược lại gỡ ô `addr` ngay (`architecture.md` mục 9.3, ba quy tắc cuối).
    4. Hợp lệ, không khớp: không làm gì.
    5. Giảm `waiting`. Bằng 0 thì `verify = Done { old: found }`, rồi gọi `finish_durable` (lệnh) hoặc phần kết thúc của `Replay`.
  - Gỡ ô ở đây được phép vì thao tác đang giữ khoá (`architecture.md` mục 6.3). Mỗi lần gỡ đều hạ `rec_live`.
  - `finish_durable` giữ nguyên hai điều kiện `committed` và `Done`; nơi nào tới sau thì gọi nó. Một lệnh chờ `Read` không chặn các lệnh sau nó trong `committing`: `complete_durable` lấy nó ra, đặt `committed` rồi đi tiếp. Lệnh khác key vì vậy có thể được trả lời trước một lệnh có LSN nhỏ hơn; điều đó hợp lệ.
  - Khoá được giữ từ bước 4 tới sau `Reply`. Kết nối đóng và `Shutdown`: như T-4.1. Lỗi đọc không bao giờ làm lệnh thất bại: lệnh vẫn trả `OK`. `Write` hoặc `Sync` lỗi là `Fatal` như cũ, kể cả khi còn `Read` đang bay.
  - **Chạy lại D0** (`recover.rs`, `architecture.md` mục 13.2 bước 3, 4):
    - Mỗi bản ghi được nhận: cập nhật bộ đếm, `replayed`, `want` như hiện nay, rồi tính khoá. Khoá đang bị giữ thì việc duyệt **dừng trước bản ghi đó**, và làm tiếp khi khoá được nhả. Không xếp bản ghi vào hàng của khoá.
    - Khoá rỗi: `begin_verify`. `Done` thì cài đặt ngay, không giữ khoá. Còn phải đọc thì giữ khoá, thêm `Pending::Replay`, phát các `Read`.
    - Trước khi phát: số `Read` xác minh đang bay cộng số cần thêm lớn hơn `REPLAY_READS_MAX` thì cũng dừng trước bản ghi đó. Số cần thêm là số ứng viên nguội, hoặc 0 khi một ứng viên trong RAM khớp key. Phải xét điều này **trước** khi cập nhật bộ đếm và trước khi gọi `begin_verify`, vì hàm đó có thể gỡ ô. Khi không có `Read` nào đang bay thì luôn được phát, để một chuỗi bucket rất dài không làm treo việc khôi phục.
    - Dừng nghĩa là cất `Replay` lại vào `self.boot` với cờ `paused`; `at` chỉ vào bản ghi chưa áp dụng. Mỗi `verify_read_done` trên một `Pending::Replay`: cập nhật, cài đặt nếu xong, nhả khoá, rồi nếu `paused` thì gọi tiếp vòng duyệt. `Read` của segment kế và `Read` xác minh được phép cùng bay; `ReadDone` của cái nào tới trước cũng đúng.
    - `Replay::reread` chỉ nói về segment đang duyệt, không về các lần đọc xác minh.
    - Bản ghi xoá hoặc đã hết hạn: `new` là không có, chỉ gỡ bản cũ. `old` bằng đúng địa chỉ mới thì không đổi gì.
    - `IndexFull` khi cài đặt là `Fatal` như hiện nay (D-22).
    - Chuỗi kết thúc: **chờ mọi `Pending::Replay` xong rồi mới** chạy `end_replay` (bước 8: "khi mọi bản ghi được nhận đã cài đặt"). Dấu hiệu mất dữ liệu (D-25) thì `Fatal` ngay, không chờ: chưa có gì được ghi.
  - **Ảnh khi chạy lại:** segment được nhận cuối cùng giữ ảnh và tính vào `ram_segs`. Khi segment kế được nhận vào chuỗi: gọi `drop_image` cho segment trước **rồi mới** `restore_d0` segment mới; một trong hai trả `false` là lỗi lập trình và gọi `fail`. Bộ đệm đang đọc (`held`) nằm ngoài ngân sách; không bao giờ có hơn một ảnh cộng một bộ đệm. Sau khi mở chỉ segment chứa đuôi còn ảnh. Segment nguội của chuỗi không vào `d0_closing` và không vào hàng vùng mới; `d0_closing` lúc này chỉ gồm segment cuối, và chỉ khi nó đã `Sealed` (đuôi rơi đúng `SEG_SIZE`).
  - `Fatal` "ram_segs … is too small" không còn. Viết lại `too_little_ram_is_fatal` của `stage3_recover.rs`: kho có chuỗi D0 dài hơn `ram_segs` vẫn mở được và GET đủ mọi key. Các test khác của file đó cho rằng mọi segment có ảnh thì sửa ở phần kiểm ảnh, giữ phần kiểm dữ liệu.
  - Bộ đếm lúc khởi động (`architecture.md` mục 13.2, 18): mỗi lần đọc lại superblock hoặc segment D0 tăng `read_retries`. Superblock vẫn hỏng sau khi đọc lại tăng `err_read` hoặc `err_corrupt`. Segment D0 không bao giờ tăng `err_corrupt`. `Read` xác minh khi chạy lại chỉ tăng `recover_verify_reads`, không tăng `ssd_reads_verify`.
  - `check_waiting_writes` nhận `Verify::Pending`. Bộ đếm thêm: `ssd_reads_verify`, `ssd_reads_bg`, `recover_verify_reads`.
  - Test bắt buộc ngoài nghiệm thu: ba `ReadDone` của một PUT về theo mọi thứ tự, trong đó một ứng viên hỏng và một khớp; hai bản ghi liên tiếp cùng key khi chạy lại mà `Read` của bản đầu về rất muộn; crash trong lúc còn `Read` xác minh của việc chạy lại, rồi mở lại.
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
- **Chạm file:** `crates/emberkv-core/src/ram.rs`, `ops.rs`, `segtab.rs`, `check.rs`, `record.rs` (nếu thêm hàm duyệt khoan dung ở đó), `recover.rs` (chỉ khi `install` đổi chữ ký), `shard.rs`; `crates/emberkv-sim/tests/stage4_evict.rs`.
- **Hợp đồng:**

```rust
// ops.rs: nơi duy nhất gỡ hoặc đổi địa chỉ một ô mà bản ghi cũ mất đi
impl Shard {
    /// Địa chỉ `home` khi bản ghi ở `addr` là bản sao nóng trong RAM.
    pub(crate) fn home_of(&self, addr: Addr) -> Option<Addr>;
    /// Gỡ ô của `probe` ở `addr`; hạ rec_live của segment chứa `addr`, và của segment chứa `home` nếu là bản sao nóng.
    pub(crate) fn unlink(&mut self, probe: Probe, addr: Addr);
}

// ram.rs
/// Các trường của một bản ghi, chép ra khỏi ảnh hoặc bộ đệm đọc trước khi sửa `segs`. `data` là key rồi value.
pub(crate) struct OwnedRec { pub lsn: Lsn, pub epoch: u32, pub expire_at: u32, pub class: Class, pub home: Option<Addr>,
                             pub key_len: usize, pub data: Vec<u8> }   // `data` lấy từ và trả về `copy_buf`
impl Shard {
    /// Chép `rec`, đang có ô của `probe` ở `addr`, vào vùng nóng. `home` của bản đích do nơi gọi đặt sẵn trong `rec`.
    /// `false`, không đổi ô nào, khi không có segment `RAM_HOT`.
    pub(crate) fn copy_to_hot(&mut self, probe: Probe, addr: Addr, rec: &OwnedRec, freq: u8, now: Time) -> bool;
    /// Bỏ ảnh của segment đã duyệt xong: `free_ram` cho segment RAM, `drop_image` cho segment D0.
    fn release_image(&mut self, seg: SegId);
}
```

  - **`rec_live` của segment D0** (`architecture.md` mục 7.1) đếm bản ghi có ô trỏ thẳng tới, hoặc có ô trỏ tới bản sao nóng của nó. Hệ quả:

| Bước | Segment nguồn | Segment đích |
|---|---|---|
| D0 hoặc đọc nguội sang bản sao nóng | D0: không đổi | `RAM_HOT`: tăng 1 |
| Bản sao nóng sang `RAM_HOT` khác | `RAM_HOT` cũ: giảm 1 | `RAM_HOT` mới: tăng 1; D0 không đổi |
| Bản sao nóng về `home` | `RAM_HOT`: giảm 1 | D0: không đổi |
| Gỡ ô, hoặc bị PUT bền đè, khi ô trỏ bản sao nóng | `RAM_HOT`: giảm 1 | D0 chứa `home`: giảm 1 |

  - Mọi chỗ gỡ ô đang gọi `index.remove` cộng `lower_live` (GET hết hạn, `drop_slot`, `install`, T-4.2) chuyển sang `unlink`; nhánh thay ô của `install` cũng hạ segment của `home`. `home` phải được đọc trước khi ô hoặc ảnh thay đổi.
  - **Hàng vùng mới:** `evictable` không lọc D0 nữa, `next_area` dùng độ dài thật của hai hàng. Hạn mức và `pick_area` không đổi.
  - **Đẩy ảnh D0** (`architecture.md` mục 8.3, bảng thứ hai):
    - Duyệt khoan dung: từ offset 64 tới `fill`; bản ghi không hợp lệ, vùng đệm, vùng rách thì nhảy tới bội kế tiếp của `BLOCK`. Mỗi bước nhảy cũng tốn một đơn vị ngân sách.
    - Không bao giờ gọi `sweep_segment` hay `clear_addr` cho segment D0, dù số bản ghi đã thăm khác `rec_total`. Ô trỏ vào bản ghi không đọc được được giữ nguyên: sau khi bỏ ảnh nó là một ô nguội, và GET xử lý nó theo `architecture.md` mục 18.
    - Sống, khoá đang bị giữ: để lại, segment vào `parked`. Sống và `freq >= HOT_ENTRY_FREQ`: chép thành bản sao nóng, `ram_to_hot` tăng 1. Còn lại: không làm gì, kể cả khi đã hết hạn; `ram_drop_expired` và `ram_drop_cold` không tăng.
    - Hết bản ghi để lại: `drop_image`. Không gọi `free_ram`, không phát `Write`, segment vẫn `Sealed`. Mọi nơi đang gọi `free_ram` ở cuối lượt duyệt (`settle`, `recheck_one`) đi qua `release_image`.
    - Chỉ segment đã `Sealed` và bền hết mới vào hàng (`queue_durable_d0` đã bảo đảm), nên bỏ ảnh không làm mất dữ liệu (INV-18).
  - **`copy_to_hot`** nhận nguồn từ ảnh hoặc từ bộ đệm đọc. Bản đích có `lsn`, `epoch`, `expire_at` như nguồn. `home` của đích: nguồn đã là bản sao nóng thì giữ `home` của nó; nguồn ở segment SSD thì là địa chỉ nguồn; bản ghi cache thì không có. `span` của ô tính từ `total_len` mới (dài hơn 8 byte khi có `home`). Không có segment `RAM_HOT`: trả `false`, không đổi gì.
  - **Đẩy vùng nóng** (`architecture.md` mục 8.4), với bản sao nóng còn sống, khoá rỗi, theo thứ tự: hết hạn thì `unlink` và `ram_drop_expired`; `freq >= HOT_KEEP_FREQ` và chép được thì `freq` giảm 1; còn lại thì về `home`: `index.replace(probe, addr, home, span_of(home.offset(), total_len - 8))`, `set_freq` 0, hạ `rec_live` của `RAM_HOT`. Về `home` không ghi vào bộ lọc và không tăng bộ đếm nào.
  - Bản ghi cache có `freq = 1` hoặc rời vùng nóng vẫn bị bỏ như chặng 2, dù kho có SSD: dòng C thuộc chặng 5.
  - **GET nguội bước 8:** sau `bump_freq`, `freq >= HOT_ENTRY_FREQ` thì chép từ bộ đệm đọc với `home = cur`, `freq` bằng 1. Value trả lời lấy từ bộ đệm đọc, dù chép được hay không. Không tăng `ram_to_hot` (bộ đếm đó chỉ cho bản ghi rời vùng mới). Không đẩy khẩn để lấy chỗ. Làm trước `release_lock`.
  - **Đẩy khẩn** (`urgent_victim`, `evict_urgent`) nay chọn cả ảnh D0. Segment có bản ghi bị khoá thì bỏ qua, thử segment kế; `walk_blocked` dùng cùng cách duyệt khoan dung cho D0 và không coi "thiếu bản ghi" là phải quét. Không có segment nào: `ERR_FULL`, không để lại dấu vết.
  - Đụng độ với việc nền trên cùng ô, xét theo khoá: GET nguội và lệnh bền giữ khoá thì việc nền để lại bản ghi; hàng đợi của khoá chỉ chạy sau khi ô đã đổi xong trong cùng `handle`. Việc nền không bao giờ giữ khoá qua hai lần gọi, vì ở chặng này nó không phát `Read`.
  - `tick` không chạy việc nền khi `Booting` (đã đúng). Khi còn segment `parked`, `WakeAt` vẫn được phát như chặng 2.
  - **`check.rs`** thêm:
    - INV-9: ô trỏ bản sao nóng thì `home` nằm trong một segment SSD đang dùng, khác `Free`, `Reserved`, `PendingFree`; bản ghi ở đó hợp lệ, cùng nhóm, key và LSN, và không có cờ bản sao.
    - INV-18 của một ô trỏ bản sao nóng được kiểm ở `home`, với độ dài `total_len - 8`.
    - INV-24: với mỗi thao tác đang giữ khoá, `cur` của `GetCold`, `found` và `old` của `Verify` (cả `WriteDur` lẫn `Replay`) phải còn một ô trỏ đúng tới, thuộc đúng khoá đó.
    - Không kiểm `rec_live` bằng `check`: `invariants.md` cho phép nó là ước lượng. Bảng ở trên được phủ bằng unit test.
    - Danh sách dòng được phép nằm ở con trỏ duyệt, `parked` và hàng vùng mới (`EVICTED`, `ram_places`) có thêm `D0`.
  - Viết lại ba test của chặng 3 khẳng định giới hạn cũ: `durable_d0_images_wait_in_the_new_area_and_are_never_evicted`, `a_new_area_of_d0_images_only_is_empty_for_eviction`, `ram_full_of_d0_images_refuses_only_writes_that_need_a_segment` (nay `ERR_FULL` do RAM chỉ xảy ra khi mọi segment đều có bản ghi bị khoá hoặc chưa bền).
  - Nghiệm thu 6 chạy bằng `Harness` với kho đủ lớn để không chạm `RESERVE_PUT`; test có cả bản không gọi `tick` giữa các lệnh để ép đẩy khẩn.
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
- **Chạm file:** `crates/emberkv-sim/src/scenario.rs`, `runner.rs`, `cli.rs` (test dùng kịch bản mặc định), `workload.rs` (chỉ khi cần thêm cách chọn key); `crates/emberkv-sim/tests/stage4_runner.rs`; các test đang khẳng định `DEFAULT_SCENARIO` là `durable-basic`: `tests/stage2_check.rs`, `tests/stage3_runner.rs`, unit test của `scenario.rs`; `crates/emberkv-sim/mutants/T-4.4-a.patch` đến `T-4.4-e.patch`.
- **Hợp đồng:**

```rust
// scenario.rs
pub struct Scenario { /* … */
    pub read_flip: Chance,             // lật một bit của bộ đệm trả về
    pub read_err: Chance,              // ReadDone mang IoError::Os(EIO)
    pub read_slow: Chance,             // độ trễ lấy từ khoảng dưới đây thay cho khoảng thường
    pub slow_lat_min_ns: u64,
    pub slow_lat_max_ns: u64,
}

// runner.rs (riêng tư)
enum ReadFault { None, Flip { bit: u64 }, Err }
// Ev::ReadDone { io, offset, len, fault: ReadFault }
// Runner: read_rng: Rng, read_blocks: BTreeSet<u64>
```

  - Mọi kịch bản có sẵn đặt ba xác suất bằng `Chance::NEVER`. `read_rng` là một nhánh mới của dòng ngẫu nhiên gốc, lấy **sau** `fault_rng`, và chỉ được rút khi xác suất tương ứng khác 0. Nhờ đó digest của các seed của kịch bản cũ không đổi vì việc này.
  - Số phận của một `Read` được chọn **lúc nộp** (`sim.md` mục 4): nếu không khối nào của vùng đọc có trong `read_blocks` thì rút lỗi (thử `read_err` trước, rồi `read_flip`), sau đó thêm mọi khối của vùng vào `read_blocks`, dù có lỗi hay không. Đọc chậm được rút độc lập và áp cho mọi `Read`. Dữ liệu lấy từ đĩa giả lúc hoàn tất, rồi mới lật bit.
  - Một khối rời `read_blocks` khi: một `Write` phủ nó hoàn tất; `Trim` phủ nó, kể cả `trim_noop`; crash (xoá cả tập). Đọc qua `DiskView` không đụng tới tập này.
  - Lỗi được tiêm ở mọi `Read` của máy, kể cả khi `Booting` và lúc quan sát sau khi mở lại. Vết trace ghi `offset`, `len` và lỗi của `Read` bị làm hỏng.
  - Việc chạy lại đọc trọn các segment D0, nên sau một crash các khối đó đã "được đọc"; lỗi trên GET và trên đọc xác minh chỉ rơi vào segment ghi từ lần mở gần nhất. Vì vậy xác suất phải khá cao.
  - **Tham số khởi đầu của `cold-read`** (chỉnh theo số đo, ghi số đo vào chú thích như `durable-basic`):

| Tham số | Giá trị khởi đầu |
|---|---|
| `ram_segs`, `ssd_segs`, `nbuckets` | 32, 256, `COLLIDE_NBUCKETS` |
| `steps`, `check_every` | 60 000, 256 |
| `durable_pct`, `get_pct`, `put_pct`, `delete_pct` | 60, 45, 45, 8 |
| value | 2 đến 8 KiB, 10% ngắn |
| key mỗi nhóm | nhiều nhất 2 048; `collide_tags = true` |
| `hot` | `Some`, khoảng 50% số seed, `recent` nhỏ hơn số key |
| `read_flip`, `read_err`, `read_slow` | 1/20, 1/40, 1/20; chậm từ 1 đến 5 ms |
| `durable` | crash 1 đến 3 lần; `small_ssd_pct = 0`, `heavy_pct = 0`; các trường khác như `durable-basic` |
| `trim_noop`, `crash` | 1/2, `NEVER` |

  - Một test đo trong `stage4_runner.rs`, theo cách `stage3_runner.rs` đã làm, chạy 100 seed và khẳng định mỗi yếu tố sau có mặt ở phần lớn số seed: tổng byte ghi vào ảnh RAM (D0 cộng cache) ít nhất ba lần `ram_segs` segment; `ssd_reads_get`, `ssd_reads_verify`, `recover_verify_reads`, `read_retries` lớn hơn 0; có bản sao nóng được tạo; có bản sao nóng về `home`; có lỗi đọc lúc `Booting` và lúc `Ready`; nhóm bền không chạm `RESERVE_PUT`. Số bước được tăng cho tới khi điều kiện quay vòng RAM đạt.
  - Mục tiêu thời gian: không quá 1 giây cho một seed ở bản release, tính cả lần chạy đôi. Vượt thì giảm việc trong `check` trước, rồi mới giảm cỡ value; không giảm số vòng quay RAM.
  - `DEFAULT_SCENARIO` đổi thành `cold-read` trong cùng commit, cùng danh sách `SCENARIOS` và các test nêu ở "Chạm file".
  - **Lỗi cấy.** Ba dòng đầu của mỗi file: `# scenario: cold-read`, `# seeds: 1000`, và dòng `# expect:` dưới đây.

| File | Sửa gì | `# expect:` |
|---|---|---|
| `T-4.4-a` | `get_read_done` coi mọi bản ghi hợp lệ là khớp key | `INV-2` |
| `T-4.4-b` | `get_read_done` giải mã mà không kiểm CRC, và không đọc lại vì CRC sai | `INV-2, INV-3, INV-5` |
| `T-4.4-c` | đẩy bản sao nóng `freq = 0` thì bỏ segment mà không đổi ô | `INV-7, INV-3, INV-6` |
| `T-4.4-d` | `inspect` không trả `Held`: bản ghi có khoá bị giữ được xử lý như thường | `INV-24, INV-7, INV-8, INV-3, INV-6` |
| `T-4.4-e` | mọi loại đọc: lần đầu hỏng được coi như đã đọc lại | `INV-23, INV-3, INV-1, INV-6, INV-19` |

  - Lỗi cấy không bị bắt trong 1 000 seed: chỉnh tham số kịch bản, không nới dòng `# expect:`. Bị bắt bằng một ID khác hoặc bằng `PANIC`: dừng và báo.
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
- **Chạm file:** `crates/emberkv-uring/src/driver.rs`, `sys.rs`, `lib.rs`, file mới `src/file.rs`; `crates/emberkv-uring/tests/file.rs`; `conn.rs` và `tests/flow.rs` cho test đóng kết nối. Không đổi `tests/net.rs` và `tests/signal.rs`.
- **Hợp đồng:**

```rust
// driver.rs
impl<M: Machine> Driver<M> {
    pub fn new(machine: M, listen: SocketAddr, hello: Hello) -> io::Result<Self>;       // như cũ: không có file
    /// `open` được gọi đúng một lần, trên luồng này, sau khi ring và file đã sẵn sàng; các hành động nó phát
    /// được thực hiện ngay. `Fatal` trong đó thành `Err`.
    pub fn with_file(listener: TcpListener, hello: Hello, file: File,
                     open: impl FnOnce(Time, &mut Vec<Action>) -> M) -> io::Result<Self>;
}

// file.rs: hàm thuần và sổ sách, không nộp lệnh
pub(crate) fn read_result(res: i32, want: u32) -> Result<(), IoError>;    // < 0: Os(-res); khác want: ShortRead
pub(crate) fn write_result(res: i32, want: u32) -> Result<(), IoError>;   // < 0: Os(-res); khác want, kể cả 0: Os(EIO)
pub(crate) fn sync_result(res: i32) -> Result<(), IoError>;               // < 0: Os(-res)
pub(crate) enum FileOp { Read { io: IoId, offset: u64, buf: AlignedBuf }, Write { io: IoId, offset: u64, buf: IoBuf },
                         Sync { io: IoId }, Trim { offset: u64, len: u64 } }
pub(crate) const FILE_OPS_MAX: usize = 512;             // Read, Write, Sync đang ở kernel
pub(crate) const TRIM_OPS_MAX: usize = 4;               // khúc Trim đang ở kernel
pub(crate) const TRIM_CHUNK: u64 = 64 << 20;

// sys.rs
/// O_RDWR | O_DIRECT | O_CLOEXEC. EINVAL: mở lại không có O_DIRECT nếu `allow_buffered`, ngược lại lỗi có nêu "O_DIRECT".
pub fn open_shard_file(path: &Path, allow_buffered: bool) -> io::Result<File>;
fn open_direct_or<F>(allow_buffered: bool, open: impl FnMut(i32) -> io::Result<F>) -> io::Result<F>;  // đối số: cờ thêm
pub fn allocate(file: &File, len: u64) -> io::Result<()>;                 // fallocate mode 0; EINTR thì gọi lại
```

  - **`user_data`:** `IoId` dùng đủ 64 bit nên không vừa 56 bit còn lại. `Driver` cấp số thứ tự riêng cho mỗi lệnh file (tăng dần, dưới 2^56), gói cùng `Kind` mới (`Read = 5`, `Write = 6`, `Sync = 7`, `Trim = 8`), và giữ bảng `số thứ tự → FileOp`. `IoId` nằm trong bảng.
  - **Tuổi thọ của bộ đệm** (`architecture.md` mục 16): `FileOp` sở hữu bộ đệm (`AlignedBuf`, hoặc `IoBuf` với `Rc` của nó) từ trước khi nộp tới khi hoàn tất của nó được lấy khỏi ring. Mục chỉ rời bảng ở `complete`. `AlignedBuf` nằm trên heap nên dời mục trong bảng không dời bộ đệm. Không mượn, đọc hay sửa bộ đệm trong lúc lệnh ở kernel. Mỗi chỗ nộp có `// SAFETY:` nêu đủ các ý này, theo mẫu của `arm_recv`.
  - **Căn hàng:** trước khi nộp, `offset`, độ dài và (với `Write`) địa chỉ đầu cửa sổ phải chia hết cho `BLOCK`, độ dài lớn hơn 0, cửa sổ `Shared` nằm trong bộ đệm. Sai là lỗi của lõi: `run` trả `Err`. Bộ đệm đọc cấp bằng `AlignedBuf::zeroed`; không cấp được thì `Err`.
  - **Nộp:** `Read`, `Write`, `Sync` vào một hàng FIFO theo thứ tự hành động, nộp theo thứ tự đó khi số lệnh ở kernel dưới `FILE_OPS_MAX`. Hàng không có giới hạn độ dài: 10 000 `Read` thì phần dư chờ trong hàng. Khi hàng đợi nộp của ring đầy mà `submit` trả lỗi thoáng qua (`EBUSY`, `EAGAIN`, `EINTR`), để phần còn lại cho vòng sau; không trả `Err`, không quay vòng tại chỗ. Vòng lặp chính gọi việc nộp sau `perform_actions` và sau mỗi lần `reap`.
  - **`Trim`:** cắt thành khúc tối đa `TRIM_CHUNK` vào một hàng riêng, tối đa `TRIM_OPS_MAX` khúc ở kernel, để một `Trim` lớn lúc mở kho không chiếm chỗ của `Read`. Lệnh là `Fallocate` với `FALLOC_FL_ZERO_RANGE | FALLOC_FL_KEEP_SIZE`. Kết quả bị bỏ qua, không sinh sự kiện.
  - **`Write` chạm `Trim`:** một `Write` có vùng giao với một khúc `Trim` phát **trước** nó mà chưa hoàn tất (ở kernel hoặc còn trong hàng) được để riêng ra, và nộp khi khúc cuối cùng nó giao đã xong, dù thành công hay lỗi. Khúc mà nó chờ được đưa lên trước mọi khúc không có `Write` nào chờ, nhưng sau các khúc đã có `Write` chờ từ trước: khúc được chờ lâu nhất nộp trước, nên các `Write` mới không vượt mãi một `Write` cũ. Các lệnh sau vượt qua nó được: lõi chỉ phát `Sync` khi đã có mọi `WriteDone`, nên không lệnh nào phụ thuộc vào thứ tự đó. `Read` không phải chờ `Trim`. Lớp này không giữ `Trim` lại: máy không được phát `Trim` trên một vùng còn I/O chưa hoàn tất của chính nó.
  - **Kết quả:** qua ba hàm thuần ở trên. `Driver` không thử lại lệnh file nào: đọc lại là việc của lõi; `Write` hoặc `Sync` lỗi thì lõi phát `Fatal` và `run` trả `Err` (D-15). `Sync` là `Fsync` với cờ `DATASYNC`. Một `Sync` hoàn tất khi máy đã `Stopped` thì không có sự kiện.
  - **Không có file** (`Driver::new`): bốn hành động vẫn cho `Err` "không hỗ trợ", nêu tên hành động.
  - **Dừng và huỷ:** sau `Stopped`, `run` không chờ các khúc `Trim` còn lại. `Drop`: bỏ mọi lệnh chưa nộp vào ring, huỷ lệnh đang chạy, chờ như hiện nay; hết `DROP_DRAIN_WAIT` mà còn lệnh thì cố ý không giải phóng cả `conns` lẫn bảng lệnh file. Lệnh đã đẩy vào hàng đợi nộp được tính là đang chạy. `Ledger` và `DropRecord` của test ghi cả lệnh file.
  - **Client đóng hẳn trong khi lệnh của nó chờ SSD** (`docs/reports/stage-2-close.md`, "Điều mang sang chặng sau"): khi `recv` trả 0, `Driver` không phân biệt được đóng hẳn với đóng một nửa, mà client đóng một nửa vẫn phải nhận đủ trả lời. Vì vậy giữ cách hiện nay, không thêm cơ chế dò: kết nối ở lại tới khi mọi lệnh của nó được trả lời; khi đó nó đóng vì đã gửi hết (`close_if_drained`), hoặc sớm hơn vì một lần gửi trả `EPIPE` hay `ECONNRESET`. Cả hai đường đưa đúng một `ConnClosed` vào máy. Phần tài nguyên bị giữ có giới hạn: tối đa `CONN_PENDING_MAX` lệnh, trong thời gian của các lần đọc đang bay. `recv` lỗi (`ECONNRESET`) thì đóng ngay như cũ. Test: client gửi 100 GET mà máy giả giữ chưa trả lời, rồi đóng hẳn; sau khi máy trả lời thì kết nối biến mất, máy nhận đúng một `ConnClosed`, kết nối khác không bị ảnh hưởng.
  - Socket nghe mở trước khi `open` chạy, nên client nối được trong lúc `Booting` và nhận `ERR_NOT_READY`. `HELLO` vẫn được trả lời.
  - `libc` và `unsafe` của `fallocate` nằm ở `sys.rs`; việc nộp lệnh nằm ở `driver.rs`. `file.rs` không có `unsafe`.
  - Test trên file thật dùng thư mục `CARGO_TARGET_TMPDIR` (ext4 trong WSL), không dùng `/tmp`. Test trên tmpfs dùng `/dev/shm`, bỏ qua có thông báo khi không ghi được. Nghiệm thu 6 và 8 có bản ngắn tối đa 5 vòng và bản đủ có `#[ignore]`.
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

### T-4.6 Server trên file và thử giết tiến trình

- **Mục tiêu:** `format` rồi `run` trên file thật; dữ liệu bền sống qua `kill -9`.
- **Đọc trước:** `architecture.md` mục 4.1 (`wall_floor`), 16, 17; `formats.md` mục 8.
- **Chạm file:** `crates/emberkv-server/src/lib.rs`, `src/main.rs`, file mới `src/store.rs`; `crates/emberkv-server/Cargo.toml` (chỉ dependency trong workspace); `crates/emberkv-server/tests/store.rs`, `tests/ram_only.rs` (khi `parse_args` đổi kiểu trả về); `crates/emberkv-sim/tests/stage4_wall.rs`.
- **Hợp đồng:**

```rust
// lib.rs
pub enum Command { RunRam(RunArgs), RunStore(StoreArgs), Format(FormatArgs) }
pub struct StoreArgs { pub dir: PathBuf, pub port: u16, pub ram_gb: f64, pub allow_buffered: bool }
pub struct FormatArgs { pub dir: PathBuf, pub shards: u16, pub shard_gb: f64, pub max_keys: u64, pub force: bool }
pub fn parse_args(args: &[String]) -> Result<Command, UsageError>;
pub fn execute(cmd: &Command) -> i32;                                   // mã thoát 0, 1; main.rs chỉ gọi hai hàm này

// store.rs
pub const RETRY_FOR: Duration = Duration::from_secs(5);
pub fn shard_path(dir: &Path, shard_id: u16) -> PathBuf;                // shard-000.dat
pub fn format_store(args: &FormatArgs) -> Result<(), String>;
pub fn open_store(args: &StoreArgs) -> Result<OpenedStore, String>;     // đã khoá, đã kiểm
pub struct OpenedStore { pub file: File, pub cfg: ShardConfig, pub hello: Hello }
```

  - **Dòng lệnh** theo `architecture.md` mục 17. `run` có `--ram-only` thì không nhận `--dir` và `--allow-buffered`; `run --dir` không nhận `--max-keys` và `--hash-seed` (lấy từ superblock). `--shards` khác 1 và `--pin` là lỗi cách dùng, mã 2, có nói rõ "chưa hỗ trợ" (chặng 8).
  - **`format`, theo thứ tự:**
    1. Tính `ssd_segs = floor(shard_gb × GiB / SEG_SIZE)` và `nbuckets = ceil(max_keys / SLOTS_PER_BUCKET)`. `ssd_segs` bằng 0 hoặc lớn hơn `MAX_SSD_SEGS`, `nbuckets` bằng 0 hoặc quá `u32`: báo lỗi. Bước này xong trước khi đụng tới file nào.
    2. Tạo thư mục nếu chưa có. Có bất kỳ `shard-*.dat` nào mà thiếu `--force`: mã 1, không đổi gì.
    3. `--force`: mở và `try_lock` từng file cũ, thử lại tới `RETRY_FOR`; sau khi có khoá thì so `(dev, ino)` của file đang mở với của đường dẫn, khác nhau thì mở và khoá lại trong cùng hạn. Hết hạn thì báo kho đang được dùng, mã 1, không xoá gì. Khoá và kiểm được hết thì mới xoá hết các file cũ, rồi đóng chúng để trả khối đĩa trước khi tạo kho mới.
    4. Xoá file tạm cũ còn sót từ một lần `format` bị giết nếu khoá được nó (bỏ qua nếu không khoá được). Tạo file tạm trong cùng thư mục với tên không khớp `shard-*.dat` bằng `create_new` (quyền `0600`), `try_lock` nó, `sys::allocate` đúng `SEG_BASE + ssd_segs × SEG_SIZE` byte. File mở theo cách thường, không cần `O_DIRECT`.
    5. Gọi `superblock::format`, thực hiện từng hành động bằng `write_all_at` và `sync_all`, theo thứ tự.
    6. `sync_all` file tạm, gắn tên thật bằng `std::fs::hard_link` (thất bại nếu tên đã tồn tại, không bao giờ thay thế; khoá gắn với inode nên vẫn được giữ), xoá tên tạm, rồi `sync_all` thư mục. Chỉ sau đó mới in "xong" và trả mã 0.
    - Lỗi từ bước 4 trở đi: xoá file tạm trước khi nhả khoá, mã 1. `run` bỏ qua file tạm còn sót; một lần `format` sau sẽ xoá nó nếu khoá được.
  - **`store_id` và `hash_seed`** (D-24): 16 byte và 8 byte, đọc bằng **hai lần đọc riêng** từ `/dev/urandom` qua `std::fs::File` (không thêm dependency, R5). Không cái nào được suy ra từ cái kia, từ đồng hồ hay từ một bộ sinh của tiến trình: `hash_seed` được gửi cho client trong `HELLO`. Đọc thiếu hoặc lỗi thì `format` thất bại, không có đường lùi. `store_id` không bao giờ được in, ghi log, đưa vào thông báo lỗi, `HELLO` hay `STATS`. Test: hai lần `format` cho hai `store_id` và hai `hash_seed` khác nhau; đầu ra của `format`, `run` và `STATS` không chứa `store_id` ở dạng hex.
  - **`run --dir`, theo thứ tự** (một hạn `RETRY_FOR` chung cho bước 2 và 5):
    1. Liệt kê `shard-*.dat`. Không có file nào: báo chưa `format`.
    2. `sys::open_shard_file`, rồi `try_lock` trên chính `File` sẽ đưa cho `Driver`; đang bị khoá thì thử lại mỗi 50 ms. Có khoá rồi thì so `(dev, ino)` của file đang mở với của đường dẫn: khác nhau nghĩa là `format --force` vừa thay file, mở lại từ đầu trong cùng hạn.
    3. Đọc 8 192 byte đầu bằng một `File` chỉ đọc khác, mở bằng `std::fs`: đọc qua file có `O_DIRECT` cần bộ đệm căn hàng, mà crate này cấm `unsafe`. Khoá nằm ở file thứ nhất, nên đóng file thứ hai không nhả khoá.
    4. Kiểm: `pick_superblock` ra một bản (không có thì nêu lỗi của từng bản; `BadLimits` nghĩa là `seg_size` hoặc `block` khác); `shard_id` khớp tên file; `nshards` bằng số file; độ dài file đúng `SEG_BASE + ssd_segs × SEG_SIZE`; `ram_segs = floor(ram_gb × GiB / SEG_SIZE)` không dưới `RAM_SEGS_MIN_SSD`. `nshards` khác 1 thì báo chưa hỗ trợ.
    5. `TcpListener::bind`; `AddrInUse` thì thử lại trong hạn. `RunRam` giữ nguyên cách cũ.
    6. `Driver::with_file(listener, hello, file, |now, out| Shard::open(cfg, now, out))`, rồi `run(stop)`, trên cùng luồng. `Hello` và `ShardConfig` lấy `nshards`, `hash_seed`, `nbuckets` từ superblock.
  - Khoá do `File` trong `Driver` giữ, nên còn tới khi tiến trình thoát. Lệnh io_uring đang bay của tiến trình bị giết cũng giữ file, nên một `Trim` hay `Write` muộn của tiến trình cũ không thể chạm kho sau khi tiến trình mới có khoá.
  - `SIGTERM` lúc đang có tải ghi: mã thoát 0. Có test, vì `Driver` không thử lại một `Write` bị tín hiệu làm ngắt; nếu test này cho thấy kernel trả `EINTR` hoặc `ECANCELED` cho `Write` thì dừng và báo, đừng tự thêm việc thử lại (D-15).
  - **Thử giết tiến trình:** test chỉ được giết server bằng `Child::kill()` của chính `Child` mà nó sinh ra, rồi `wait()`. Không dùng `pkill`, `killall`, không tìm tiến trình theo tên hay theo cổng. Helper `Server` giữ `Child` và giết nó trong `Drop`, để test hoảng loạn không để sót tiến trình.
    - Mỗi vòng: một luồng PUT và DELETE dồn theo lô, value tối đa 1 KiB mang số phiên bản; giết sau một khoảng ngẫu nhiên 5 đến 200 ms (seed in ra khi trượt); mở lại; chờ sẵn sàng; đọc mọi key.
    - Với mỗi key, kết quả hợp lệ là phiên bản đã xác nhận cuối cùng, hoặc bất kỳ phiên bản nào **gửi sau** nó mà chưa có trả lời. Phiên bản đọc được trở thành phiên bản đã xác nhận cho vòng sau.
    - Chờ sẵn sàng: lặp GET cho tới khi hết `ERR_NOT_READY` và hết lỗi kết nối, tối đa 10 giây.
    - D0 không trả chỗ ở chặng này: kho 1 GiB, ghi tối đa khoảng 2 MiB mỗi vòng, `--ram-gb 0.0625`, và `format --force` lại sau mỗi 50 vòng.
  - Thư mục của test nằm trong `CARGO_TARGET_TMPDIR`, mỗi test một thư mục riêng, xoá khi xong. Test có tiến trình thật dùng chung khoá `SPAWN` như `ram_only.rs`.
  - Nghiệm thu 6 chủ yếu kiểm mã đã có; tìm thấy lỗi thì sửa ở `shard.rs` hoặc `recover.rs` và nêu trong báo cáo.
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
- **Chạm file:** `scripts/bench.sh`, `crates/emberkv-bench/src/lib.rs` (chỉ thêm `--class` cho `mix`).
- **Hợp đồng:**
  - `emberkv-bench mix` nhận `--class cache|durable`, mặc định `cache`, dùng `class_of` như `fill`; GET và PUT của `mix` theo nhóm đó. Dòng cách dùng được cập nhật.
  - `scripts/bench.sh cold`, theo mẫu của `bench_h1`:
    1. Build release. Tạo thư mục tạm riêng bằng `mktemp -d` dưới `target/` của repo (ext4, không phải tmpfs).
    2. `emberkv-server format --shards 1 --shard-gb 2 --max-keys <số key>`, rồi `run --ram-gb 0.0625` (64 segment).
    3. Chờ sẵn sàng bằng `emberkv-bench stats` thành công. Cổng mở được chưa đủ: shard còn có thể đang `Booting`.
    4. `fill --class durable` với value 4 096 byte, key 16 byte; số key sao cho tổng key cộng value bằng 10 lần RAM (mặc định 160 000; đổi được bằng `COLD_KEYS`, `COLD_SECONDS`).
    5. Chạy `mix --class durable --get-pct 100 --zipf 0.99` một lượt ngắn để hâm vùng nóng, lấy `STATS`, chạy lượt đo (mặc định 30 giây), lấy `STATS` lần nữa.
    6. In một dòng: `cold: ram_hit=<Δhit_ram_durable/Δget_durable> reads_per_cold_get=<Δssd_reads_get/Δhit_ssd_durable> gets=<…> cold_gets=<…> read_retries=<…>`.
  - Kết thúc với mã khác 0 khi: một lệnh con thất bại, `Δhit_ssd_durable` bằng 0, hoặc `Δmiss_durable`, `Δerr_corrupt`, `Δerr_read` khác 0. Script chỉ in số; so với ngưỡng là việc của báo cáo.
  - `cleanup` dừng server bằng `TERM` tới đúng PID script đã sinh, chờ nó thoát, rồi chỉ xoá thư mục tạm do chính script tạo.
  - Tỷ số vượt 1,00 là do ứng viên trùng tag và lần đọc lại. Vượt 1,01 là lỗi cần tìm nguyên nhân, không phải tham số cần chỉnh.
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
