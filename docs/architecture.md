# Thiết kế chi tiết

File này mô tả cấu trúc code và thuật toán. Định dạng từng byte nằm ở `formats.md`. Mỗi mục ghi chặng nào hiện thực nó.

## 1. Nguyên tắc

1. **Lõi là máy trạng thái thuần.** Lõi nhận sự kiện và trả ra hành động. Nó không gọi hệ điều hành, không đọc đồng hồ, không sinh số ngẫu nhiên. Cùng một chuỗi sự kiện luôn cho cùng một chuỗi hành động.
2. **Một shard, một luồng.** Không có khoá, không có biến dùng chung giữa các shard.
3. **Không tin dữ liệu ngoài.** Mọi byte đọc từ SSD hoặc từ mạng đều được kiểm trước khi dùng.
4. **Lỗi ghi là lỗi chết.** Ghi hoặc fsync trả lỗi thì shard dừng. Không thử lại (D-15).
5. **Bộ đếm chỉ để ước lượng.** Không quyết định nào về xoá dữ liệu bền được dựa vào bộ đếm.

## 2. Công nghệ

| Hạng mục | Chọn | Ghi chú |
|---|---|---|
| Ngôn ngữ | Rust stable, edition 2021 | Phiên bản ghim trong `rust-toolchain.toml` ở chặng 0 |
| Hệ điều hành | Linux x86-64, kernel từ 6.1 | WSL2 dùng được cho phát triển và mô phỏng |
| I/O | io_uring, file mở bằng `O_DIRECT` | Mỗi shard một ring |
| Build | Cargo workspace | |
| Kiểm | `cargo fmt`, `cargo clippy`, `cargo test`, bộ mô phỏng tự viết | |

Thư viện ngoài được phép:

| Crate | Dòng trong `Cargo.toml` | Dùng ở | Loại | Vì sao |
|---|---|---|---|---|
| `io-uring` | `io-uring = "0.7"` | `emberkv-uring` | chạy | Lớp gọi io_uring mỏng |
| `libc` | `libc = "0.2"` | `emberkv-uring` | chạy | Cờ mở file, `fallocate`, tín hiệu, ghim lõi, đồng hồ |
| `xxhash-rust` | `xxhash-rust = { version = "0.8", features = ["xxh64"] }` | `emberkv-hash`, chỉ `[dev-dependencies]` | chỉ khi test | Đối chiếu XXH64 tự viết |
| `crc32c` | `crc32c = "0.6"` | `emberkv-hash`, chỉ `[dev-dependencies]` | chỉ khi test | Đối chiếu CRC32C tự viết |

Ngoài bảng này là cần `D-n`. Không dùng Tokio, không dùng runtime async nào, không dùng thư viện lưu trữ nào.

## 3. Bố cục workspace

```
Cargo.toml                 workspace
Cargo.lock                 được commit
rust-toolchain.toml
scripts/                   check.sh, lint-core.sh, sim.sh, bench.sh, mutants.sh (chặng 9 thêm bench-env.sh)
docs/                      gói tài liệu; thêm reports/, bugs/, và bench/ (chặng 9)
crates/
  emberkv-buf/              bộ đệm căn 4096 byte; hằng ALIGN
  emberkv-hash/             XXH64 và CRC32C tự viết; Class, KeyHash, giới hạn key và value
  emberkv-core/             máy trạng thái của shard; không I/O; cấm unsafe
  emberkv-proto/            mã hoá và giải mã giao thức; thuần
  emberkv-sim/              bộ mô phỏng tất định, mô hình tham chiếu, bộ kiểm
  emberkv-uring/            vòng lặp io_uring: socket, file, hẹn giờ; module sys bọc mọi lời gọi libc
  emberkv-server/           chương trình chạy: tạo kho, mở kho, sinh luồng shard
  emberkv-client/           thư viện client đồng bộ, có định tuyến theo shard
  emberkv-bench/            máy phát tải và phát lại trace
```

Mọi crate có `Cargo.toml` và `src/lib.rs`. Ba crate chương trình (`emberkv-sim`, `emberkv-server`, `emberkv-bench`) có thêm `src/main.rs`: `lib.rs` chứa mọi module (`pub mod …`), còn `main.rs` chỉ phân tích dòng lệnh rồi gọi vào thư viện. Nhờ vậy test tích hợp gọi được vào cả ba.

Phụ thuộc được phép giữa các crate. Mũi tên nghĩa là "dùng".

```
emberkv-buf    → (không gì)
emberkv-hash   → (không gì)
emberkv-core   → emberkv-buf, emberkv-hash
emberkv-proto  → emberkv-hash
emberkv-sim    → emberkv-core, emberkv-proto, emberkv-buf, emberkv-hash
emberkv-uring  → emberkv-core, emberkv-proto, emberkv-buf
emberkv-server → emberkv-uring, emberkv-core, emberkv-proto, emberkv-buf
emberkv-client → emberkv-proto, emberkv-hash
emberkv-bench  → emberkv-client, emberkv-proto, emberkv-hash
                (từ chặng 9 thêm emberkv-uring, emberkv-core, emberkv-buf cho chế độ nhúng và fsync-floor)
```

- `emberkv-core` không bao giờ phụ thuộc `emberkv-uring`, `emberkv-sim` hay `emberkv-proto`.
- `[dev-dependencies]`: `emberkv-uring`, `emberkv-server`, `emberkv-bench` được dùng `emberkv-client` để viết test tích hợp.
- Test cần đĩa giả hoặc cần chạy lõi qua nhiều sự kiện đặt ở `crates/emberkv-sim/tests/` (lõi không phụ thuộc `emberkv-sim`). Test đơn vị thuần hàm ở lại trong `emberkv-core`.
- `unsafe` chỉ có ở `emberkv-buf` và `emberkv-uring`. Mọi lời gọi `libc` (tín hiệu, ghim lõi, `fallocate`, đồng hồ) nằm trong module `emberkv_uring::sys` và được bọc thành hàm an toàn. `emberkv-server` có `#![forbid(unsafe_code)]`.
- Module `emberkv_uring::sys` gồm các hàm an toàn bọc `libc`: cờ dừng theo tín hiệu và đồng hồ (chặng 2), cấp chỗ file (chặng 4), ghim lõi (chặng 8).

Hằng số và kiểu dùng chung nằm ở crate đáy, vì crate ở trên không được kéo ngược lõi:

- `emberkv-buf`: `pub const ALIGN: usize = 4096;`. Trong lõi: `pub const BLOCK: u32 = emberkv_buf::ALIGN as u32;`.
- `emberkv-hash` chứa: `xxh64`, `key_hash`, `crc32c`, `Crc32c`, `Class`, `KeyHash` (với `shard`, `bucket`, `tag`, `hm`, `hs`), và `KEY_MIN`, `KEY_MAX`, `VAL_MAX`. `emberkv-core` xuất lại (`pub use`) các thứ này ở `types` và `consts`. `emberkv-proto` và `emberkv-client` lấy chúng từ `emberkv-hash`.
- Hằng của giao thức (`PROTO_VER`, `FRAME_REQ_MIN`, `FRAME_REQ_MAX`, `FRAME_RESP_MIN`) khai báo ở `emberkv-proto`; giá trị ở `protocol.md` mục 1.

Module trong `emberkv-core`. Mỗi module là một file `crates/emberkv-core/src/<tên>.rs`.

| Module | Trách nhiệm | Chặng |
|---|---|---|
| `consts` | Hằng số ở `formats.md` mục 1; `BLOCK`; xuất lại `KEY_MIN`, `KEY_MAX`, `VAL_MAX` | 1 |
| `types` | `SegId`, `Addr`, `Slot`, `Lsn`, `Time`, `Stream`, `ttl_class`, `span_of`; xuất lại `Class`, `KeyHash` | 1 |
| `api` | `Event`, `Action`, `Op`, `Response`, `IoBuf`, `IoId`, `IoError`, `ShardConfig`, `Machine`, `Phase`, `DiskView` | 1 |
| `record` | Mã hoá, giải mã, kiểm bản ghi; duyệt segment | 2 |
| `index` | Bảng chính, vùng tràn, tra, chèn, thay, gỡ | 2 |
| `segtab` | Bảng segment, cấp phát, trạng thái, hàng FIFO | 2, 3 |
| `ram` | Vùng mới, vùng nóng, bộ lọc "vừa bị bỏ", đẩy khỏi RAM | 2, 4, 5 |
| `ops` | Xử lý GET, PUT, DELETE; bảng thao tác đang chờ; khoá theo key | 2, 3, 4 |
| `shard` | Struct `Shard`, vòng đời, `handle`, `tick` | 2 trở đi |
| `io` | Bảng I/O đang chờ `IoTable` | 3 |
| `superblock` | Mã hoá, chọn bản, `format` | 3 |
| `commit` | Log D0, commit theo lô | 3 |
| `recover` | Khởi động, chạy lại D0, nạp checkpoint | 3, 4, 6 |
| `cstream` | Dòng cache trên SSD: nhận vào, ghi, hết hạn, đẩy | 5 |
| `ckpt` | Checkpoint | 6 |
| `cleaner` | Bộ dọn nhóm bền | 7 |
| `sched` | Lịch việc nền trong `tick` | 2 trở đi |
| `stats` | Bộ đếm | 2 trở đi |
| `check` | `check_invariants()` cho bộ mô phỏng | 2 trở đi |

## 4. Mô hình lõi

Hiện thực: chặng 1 (kiểu), chặng 2 trở đi (hành vi).

### 4.1 Kiểu chính

```rust
pub struct Time { pub mono_ns: u64, pub wall_s: u32 }      // module types

pub enum Class { Cache = 0, Durable = 1 }                  // emberkv-hash; lõi xuất lại

pub enum Op {
    Get    { class: Class, key: Vec<u8> },
    Put    { class: Class, key: Vec<u8>, value: Vec<u8>, ttl_s: u32 },
    Delete { class: Class, key: Vec<u8> },
    Stats,
}

pub enum Event {
    Request   { conn: u64, req_id: u32, op: Op },
    ConnClosed{ conn: u64 },
    ReadDone  { io: IoId, result: Result<AlignedBuf, IoError> },
    WriteDone { io: IoId, result: Result<(), IoError> },
    SyncDone  { io: IoId, result: Result<(), IoError> },
    Shutdown,
}

pub enum Action {
    Reply { conn: u64, req_id: u32, resp: Response },
    Read  { io: IoId, offset: u64, len: u32 },
    Write { io: IoId, offset: u64, buf: IoBuf },
    Sync  { io: IoId },
    Trim  { offset: u64, len: u64 },
    WakeAt{ mono_ns: u64 },
    Stopped,
    Fatal { reason: String },
}

pub enum IoBuf {
    Owned(AlignedBuf),
    Shared { buf: Rc<AlignedBuf>, start: u32, len: u32 },
}

pub struct Shard { /* riêng tư */ }

impl Shard {
    pub fn open(cfg: ShardConfig, now: Time, out: &mut Vec<Action>) -> Shard;
    pub fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>);
    pub fn tick(&mut self, now: Time, out: &mut Vec<Action>);
    pub fn check_invariants(&self, disk: &dyn DiskView) -> Result<(), String>;
    pub fn phase(&self) -> Phase;
    pub fn stats(&self) -> &Stats;
}
```

Các kiểu còn lại của module `api`:

```rust
pub struct IoId(pub u64);
pub enum IoError { Os(i32), ShortRead }          // errno của hệ điều hành; đọc thiếu byte
pub enum Phase { Booting, Ready, Draining, Stopped }

pub struct ShardConfig {
    pub shard_id: u16,
    pub ram_segs: u32,
    pub ram_only: bool,
    // Chỉ dùng khi ram_only = true. Kho có file lấy ba giá trị này từ superblock:
    pub nshards: u16,
    pub hash_seed: u64,
    pub nbuckets: u32,
    // Núm chỉnh của checkpoint (chặng 6). Mặc định: CKPT_D0_BYTES, CKPT_MAX_INTERVAL_S:
    pub ckpt_d0_bytes: u64,
    pub ckpt_max_interval_s: u32,
    pub ckpt_pages_per_tick: u32,   // mặc định CKPT_PAGES_PER_TICK
}

pub trait DiskView {
    fn read_at(&self, offset: u64, len: usize) -> Vec<u8>;
    fn is_stable(&self, offset: u64, len: usize) -> bool;
}

pub trait Machine {
    fn handle(&mut self, now: Time, ev: Event, out: &mut Vec<Action>);
    fn tick(&mut self, now: Time, out: &mut Vec<Action>);
    fn check_invariants(&self, disk: &dyn DiskView) -> Result<(), String>;
    /// Bản nhẹ của check_invariants: không đọc value, không tính CRC của bản ghi (sim.md mục 6.4).
    fn check_quick(&self, disk: &dyn DiskView) -> Result<(), String> { self.check_invariants(disk) }
    fn phase(&self) -> Phase;
}

pub enum Response {
    Ok, Value(Vec<u8>), NotFound, Stats(String),
    ErrFull, ErrTooLarge, ErrBadRequest, ErrWrongShard, ErrCorrupt, ErrShuttingDown, ErrNotReady,
}
```

- `Shard` hiện thực trait `Machine`: bốn hàm bắt buộc `handle`, `tick`, `check_invariants`, `phase`, và `check_quick` (từ T-2.6). Máy khác được dùng bản mặc định của `check_quick`. Lớp điều khiển chỉ biết tới `Machine`, nhờ vậy bộ mô phỏng chạy được cả shard thật lẫn kho đồ chơi ở chặng 1.
- `Response` ứng với bảng trạng thái ở `protocol.md` mục 3, riêng `OK` tách thành `Ok`, `Value(Vec<u8>)`, `Stats(String)`.
- `DiskView`: `read_at` trả phần đã bền phủ bởi các lần ghi đã hoàn tất; `is_stable` cho biết cả vùng đã được fsync. `check_invariants` dùng `is_stable` cho INV-17 và INV-18.
- Chuỗi lỗi của `check_invariants` bắt đầu bằng ID bất biến, ví dụ `INV-7: …`.
- `ShardConfig` của kho có file: sau khi đọc superblock, lõi kiểm `shard_id` khớp rồi lấy `nshards`, `hash_seed`, `nbuckets`, `ssd_segs` từ đó. `shard_id` không khớp thì `Fatal`.
- `ram_segs` nhỏ hơn `RAM_SEGS_MIN` (thuần RAM) hoặc `RAM_SEGS_MIN_SSD` (có SSD) thì `Shard::open` phát `Fatal`.

Quy ước:

- `offset` và `len` của `Read` và `Write` luôn là bội của `BLOCK`. `offset` tính trong file của shard.
- Mỗi `Read`, `Write`, `Sync` được đáp lại bằng đúng một sự kiện `...Done` mang cùng `io`. `Trim` không có sự kiện đáp lại.
- `IoId` do lõi cấp, không dùng lại khi hành động còn đang chờ.
- Một `Sync` chỉ bảo đảm cho các `Write` đã có `WriteDone` trước khi `Sync` được phát. Lõi không bao giờ phát `Sync` cho một việc khi còn `Write` của việc đó chưa có `WriteDone`.
- Lõi không giữ tham chiếu nào ra ngoài. Mọi bộ đệm chuyển qua lại bằng quyền sở hữu hoặc `Rc`.

Thời gian của kho:

- Lớp điều khiển đưa đồng hồ thô vào `Time`. Lõi tự kẹp: mọi phép tính hạn và so hạn dùng `wall = max(now.wall_s, wall_floor)`.
- `wall_floor` được nạp từ superblock (và mục trạng thái của checkpoint) lúc mở, tăng theo `wall` lớn nhất từng thấy, và được ghi ra ở mỗi lần ghi superblock. Shard thuần RAM bắt đầu với `wall_floor = 0`.
- Hệ quả: trong một lần chạy `wall` không bao giờ lùi. Khi đồng hồ hệ thống bị vặn lùi giữa hai lần chạy, thời gian của kho đứng yên ở `wall_floor` cho tới khi đồng hồ thật vượt qua nó.
- Ở các mục sau, "thời gian của kho" và `wall` đều chỉ giá trị này.

### 4.2 Vòng đời của shard

```
Booting ──nạp xong──▶ Ready ──Shutdown──▶ Draining ──xong──▶ Stopped
   │                                                            ▲
   └──────────────── lỗi không khôi phục được: Fatal ───────────┘
```

- `Booting`: `open` phát các lệnh đọc superblock. Mọi `Request` tới lúc này nhận `ERR_NOT_READY`. `Shutdown` tới lúc này được ghi nhớ, và shard chuyển sang `Draining` ngay khi tới `Ready`. Shard thuần RAM (`ram_only = true`) sang `Ready` ngay trong `open`, không phát hành động nào.
- `Ready`: phục vụ bình thường.
- `Draining`: request tới từ lúc này nhận `ERR_SHUTTING_DOWN`. Request đã tới trước `Shutdown`, kể cả request đang xếp hàng sau một khoá, được làm xong và trả lời bình thường. Sau đó shard làm các bước tắt êm ở mục 13.3.
- `Stopped`: phát `Action::Stopped`. Sau đó lõi bỏ qua mọi sự kiện.
- `Fatal`: lõi phát `Action::Fatal`, sang `Stopped` mà không phát `Action::Stopped`, và bỏ qua mọi sự kiện về sau.
- `phase()` trả giai đoạn hiện tại.

`Shutdown` theo chặng. Chặng 2: không có thao tác nào chờ, nên `Stopped` được phát ngay trong lần `handle` nhận `Shutdown`. Chặng 3 đến 5: làm bước 1 và 2 của mục 13.3 rồi phát `Stopped`. Từ chặng 6: đủ sáu bước.

### 4.3 Lớp điều khiển phải làm gì

Lớp điều khiển là `emberkv-uring` hoặc `emberkv-sim`. Vòng lặp của nó:

1. Lấy các sự kiện đã sẵn sàng. Với mỗi sự kiện gọi `handle`.
2. Gọi `tick` một lần.
3. Thực hiện mọi hành động trong `out` theo đúng thứ tự phát ra.
4. Ngủ tới khi có sự kiện mới hoặc tới mốc `WakeAt` sớm nhất.

- `emberkv-uring` gọi `tick` sau mỗi lô sự kiện. `emberkv-sim` gọi `tick` sau từng sự kiện (`sim.md` mục 2).
- Khi còn việc nền dang dở, `tick` phát `WakeAt` sau `TICK_WAKE_NS` (mục 15), nên `tick` được gọi lại ít nhất mỗi mili giây khi shard không rảnh.
- Lớp điều khiển đưa đồng hồ thô vào `Time`. Việc kẹp theo `wall_floor` do lõi làm (mục 4.1).

## 5. Định danh

Băm và cách chia bit: `formats.md` mục 2. Địa chỉ: `formats.md` mục 3. `KeyHash` và `Class` nằm ở `emberkv-hash`, để lõi, `emberkv-proto` và client dùng chung một bản.

Shard kiểm mọi request: nếu `shard` tính từ băm khác `shard_id` của mình thì trả `ERR_WRONG_SHARD`. Client lấy `nshards` và `hash_seed` qua lệnh `HELLO` (`protocol.md` mục 4).

## 6. Chỉ mục

Hiện thực: chặng 2. Cấu trúc: `formats.md` mục 4 và 5.

### 6.1 Thao tác

```rust
pub struct Probe { pub hm: u32, pub tag: u16, pub class: Class }

pub fn candidates(&self, p: Probe) -> Candidates;      // mọi ô khớp tag và nhóm, theo thứ tự duyệt
pub fn insert(&mut self, p: Probe, addr: Addr, span: u8, freq: u8) -> Result<(), IndexFull>; // D-22
pub fn replace(&mut self, p: Probe, old: Addr, new: Addr, span: u8) -> bool;
pub fn remove(&mut self, p: Probe, addr: Addr) -> bool;
pub fn bump_freq(&mut self, p: Probe, addr: Addr);
pub fn set_freq(&mut self, p: Probe, addr: Addr, freq: u8);
pub fn remove_where(&mut self, f: impl FnMut(u32, Slot) -> bool) -> u64;
```

- Bảy thao tác trên, `Probe`, `Index`, `SegTab`, `SegMeta` đều `pub`.
- `Candidates` là kiểu tự viết, giữ 8 ô trên ngăn xếp và tràn sang `Vec`; có `len`, `is_empty`, `iter`.
- Mọi thao tác sửa xác định ô bằng cặp (vị trí băm, địa chỉ). Không giữ con trỏ tới ô qua một lần chờ I/O, vì vùng tràn có thể đổi.
- `insert` tìm ô rỗng đầu tiên theo thứ tự duyệt. Hết chỗ thì lấy một bucket tràn từ danh sách rỗi, hoặc mở rộng vùng tràn thêm một trang.
- `remove` làm rỗng ô. Nếu bucket tràn trở nên rỗng hẳn thì gỡ nó khỏi chuỗi và trả về danh sách rỗi.
- `remove_where`: đối số đầu của `f` là số bucket chính. Hàm gỡ mọi ô mà `f` trả `true` và trả số ô đã gỡ; bucket tràn trở nên rỗng được gỡ khỏi chuỗi như ở `remove`. Dùng cho hai việc: gỡ mọi ô nhóm cache khi khôi phục (mục 13.2), và quét chỉ mục khi một segment cache có bản ghi hỏng (mục 7.4).
- Bucket tràn nằm trong danh sách rỗi luôn toàn byte 0, kể cả word 7. Danh sách rỗi được giữ bằng một cấu trúc riêng, không xâu qua word 7.
- Checkpoint đọc và nạp chỉ mục theo trang bằng `export_page` và `import_page` (mục 12.3, 13.1).

### 6.2 Quy tắc khi trùng tag

So tag không chứng minh được đúng key. Chỉ so key trên bản ghi mới chắc. Ở mọi chỗ trong tài liệu này, "so key" nghĩa là so cả byte của key lẫn bit nhóm trong `flags` của bản ghi với nhóm của ô. Bảng dưới áp cho mỗi ô ứng viên khi PUT hoặc DELETE:

| Ô ứng viên | Bản ghi đang ở | Xử lý |
|---|---|---|
| Nhóm cache | RAM | So key. Bằng nhau thì đây là bản cũ của key. Khác thì bỏ qua ô này |
| Nhóm cache | Chỉ trên SSD | Gỡ ô mà không đọc (D-13). Nếu đó là key khác thì key ấy bị bỏ, điều nhóm cache cho phép |
| Nhóm bền | RAM | So key như trên |
| Nhóm bền | Chỉ trên SSD | Đọc bản ghi để so key. Lần đọc chạy song song với commit. Lần đọc hỏng: mục 18 |
| Khác nhóm với lệnh | bất kỳ | Không phải ứng viên; bộ lọc `class` đã loại |

Hệ quả cần nhớ: một lệnh ghi hoặc xoá nhóm cache gỡ **mọi** ô cache nguội cùng tag trong chuỗi bucket, không chỉ ô đầu tiên. Nhờ vậy không bao giờ còn sót một bản cũ của chính key đó (INV-3). Ô cache nguội chỉ có từ chặng 5.

Khi GET, mọi ứng viên đều được so key. GET không bao giờ trả value của key khác (INV-2).

### 6.3 Khoá theo key

Hiện thực: bảng khoá ở chặng 2, thao tác giữ khoá từ chặng 3, quy tắc cho việc nền từ chặng 4.

Thao tác cần chờ I/O phải giữ thứ tự với các thao tác khác trên cùng key.

- Khoá là bộ ba (số bucket chính, tag, nhóm), gói thành một `u64`.
- Bảng khoá là `BTreeMap<u64, VecDeque<OpId>>`.
- Một thao tác tới: nếu khoá đang bị giữ thì xếp vào hàng. Ngược lại thì chạy. Nếu nó phải chờ I/O thì giữ khoá cho tới khi trả lời xong.
- Khi nhả khoá: lấy thao tác đầu hàng ra chạy lại từ đầu, lặp tới khi hàng rỗng hoặc có thao tác giữ khoá.
- Thao tác xếp hàng sau khoá giữ `Time` lúc nó tới. `expire_at` luôn tính từ thời gian của kho lúc request tới shard, không phải lúc nó được chạy lại.

Mọi thao tác chờ I/O đều giữ khoá: GET nguội, PUT bền, DELETE bền. PUT và DELETE nhóm cache không bao giờ chờ I/O nên không giữ khoá, nhưng vẫn phải xếp hàng nếu khoá đang bị giữ. Khoá gồm cả nhóm, nên lệnh nhóm cache không bao giờ chờ lệnh nhóm bền.

**Việc nền và khoá.** Trong lúc một khoá bị giữ, chỉ thao tác đang giữ khoá được đổi, gỡ hay chuyển các ô thuộc khoá đó (mọi ô cùng bucket chính, tag, nhóm). Việc nền (đẩy khỏi RAM, hết hạn segment cache, đẩy segment cache, bộ dọn) khi gặp một bản ghi còn sống mà khoá của nó đang bị giữ thì bỏ qua bản ghi đó và quay lại sau; segment chứa nó chưa được giải phóng cho tới khi mọi bản ghi như vậy đã được xử lý. Khoá chỉ bị giữ trong lúc chờ I/O nên việc nền chỉ chậm vài tick. Nhờ quy tắc này, kết quả đọc xác minh và địa chỉ ứng viên mà một thao tác đang chờ ghi nhớ luôn còn đúng khi nó chạy tiếp (INV-24).

## 7. Segment và dòng ghi

Hiện thực: chặng 2 (RAM), 3 (D0), 5 (dòng cache), 6 (CKPT), 7 (D1, D2).

### 7.1 Bảng segment

Một mục cho mỗi mã segment đang dùng:

```rust
pub struct SegMeta {
    pub state: SegState,
    pub stream: Stream,
    pub image: Option<SegImage>,  // ảnh trong RAM
    pub fill: u32,                // byte đã nối vào
    pub flushed: u32,             // byte đã nộp lệnh ghi (dòng D và CKPT)
    pub durable: u32,             // byte đã được fsync xác nhận
    pub rec_total: u32,           // số bản ghi đã nối vào
    pub rec_live: u32,            // ước lượng
    pub max_expire: u32,          // hạn xa nhất; 0 nếu có bản ghi không hạn
    pub seg_seq: u64,
    pub first_lsn: u64, pub last_lsn: u64,
    pub bad: bool,                // segment bị cách ly (mục 7.4)
    pub free_at_alloc: u32,       // số segment rỗi lúc cấp (INV-16)
    pub reserve_at_alloc: u32,    // mức dự trữ áp cho dòng của nó lúc cấp (INV-16)
}

pub enum SegState { Free = 0, Reserved = 1, Open = 2, Sealed = 3, PendingFree = 4 }   // mã số trùng mã trong checkpoint
pub enum SegImage { Mutable(AlignedBuf), Frozen(Rc<AlignedBuf>) }
```

- Segment SSD dùng mảng theo `seg_id`. Segment chỉ trong RAM dùng mảng thứ hai theo `seg_id - RAM_SEG_BASE`.
- Một địa chỉ đọc được từ RAM khi segment của nó có `image`.
- Ảnh của một segment được xoá trắng mỗi lần cấp, kể cả khi bộ đệm được dùng lại.
- `seg_seq` là bộ đếm chung của shard cho mọi dòng, kể cả segment RAM, bắt đầu từ 1. Mỗi segment nhận số kế tiếp lúc được mở.
- `rec_live` đếm bản ghi còn sống theo nghĩa ở mục 14.3 bước 4: có ô trỏ thẳng vào nó, hoặc có ô trỏ tới bản sao nóng của nó. Nó giảm khi ô như vậy bị gỡ hoặc bị thay bằng một bản ghi khác. Chép một bản ghi bền thành bản sao nóng, và trỏ ô về `home` khi bản sao bị đẩy, không đổi `rec_live` của segment chứa bản gốc. Nó chỉ dùng để quyết khi nào dọn và chọn segment nào, không bao giờ để trả segment.
- `free_at_alloc` và `reserve_at_alloc` được ghi lúc segment SSD được lấy khỏi danh sách rỗi. `free_at_alloc` là số segment rỗi ngay trước khi lấy, tính theo đúng cách đã dùng để quyết việc cấp (mục 7.2). `reserve_at_alloc` theo dòng: CKPT là 0; D1, D2 là `RESERVE_CKPT`; D0 là `RESERVE_CLEAN`; dòng C là `RESERVE_PUT`. Bộ kiểm cấu trúc đòi `free_at_alloc > reserve_at_alloc` với mọi segment SSD đang dùng (INV-16).
- Segment RAM, và mọi segment được dựng lại lúc mở kho (mục 13.5), có `bad = false`, `free_at_alloc = NONE_U32`, `reserve_at_alloc = 0`.

### 7.2 Cấp phát segment SSD

- Danh sách rỗi là `BTreeSet<SegId>`. Luôn lấy mã nhỏ nhất. Số segment rỗi là số segment ở trạng thái `Free`.
- Gọi `N` là số segment một checkpoint cần. Ở chặng 3 đến 5, `N = 0`. Từ chặng 6: `N = ceil((n_main_pages × 4128 + n_overflow_slots × 8 + n_segs_in_use × 32 + 4096) / (SEG_SIZE − 64)) + 1`, tính lại từ cỡ chỉ mục hiện tại mỗi khi cần quyết việc cấp phát. `n_segs_in_use` là số segment SSD khác `Free`.
- Các mức dự trữ, tính theo số segment rỗi:

| Tên | Giá trị | Khi số segment rỗi không lớn hơn mức này |
|---|---|---|
| `RESERVE_CKPT` | `2 × N + 2` | Chỉ dòng CKPT được cấp segment |
| `RESERVE_CLEAN` | `RESERVE_CKPT + RESERVE_CLEAN_SEGS` | Thêm D1, D2 (bộ dọn) |
| `RESERVE_DELETE` | `RESERVE_CLEAN + RESERVE_DELETE_SEGS` | Thêm D0; lệnh DELETE bền bị từ chối bằng `ERR_FULL` |
| `RESERVE_PUT` | `RESERVE_DELETE + RESERVE_PUT_SEGS` | Lệnh PUT bền bị từ chối bằng `ERR_FULL`; dòng C không được cấp segment |
| `LOW_WATER` | `RESERVE_PUT + max(LOW_WATER_MIN_SEGS, LOW_WATER_PCT% số segment)` | Mọi dòng vẫn được cấp, nhưng việc thu hồi chạy |

- Phần đệm là `LOW_WATER − RESERVE_PUT`. Bộ dọn cần nó, vì chỗ bộ dọn thu được chỉ dùng lại được sau một checkpoint: từ lúc bắt đầu dọn tới lúc checkpoint có hiệu lực, lệnh bền và bản chép của bộ dọn đều lấy segment từ phần đệm.
- Bảng đọc từ trên xuống: mỗi dòng thêm quyền so với dòng trên nó. Một dòng ghi được cấp segment khi số rỗi lớn hơn mức của nó: CKPT lớn hơn 0; D1, D2 lớn hơn `RESERVE_CKPT`; D0 lớn hơn `RESERVE_CLEAN`; dòng C lớn hơn `RESERVE_PUT`.
- Khi so với `RESERVE_CLEAN`, `RESERVE_DELETE`, `RESERVE_PUT` và `LOW_WATER`, số segment rỗi được cộng thêm số segment mà checkpoint đang chạy đã lấy. Các segment đó được bù lại khi checkpoint có hiệu lực và checkpoint cũ được trả, nên một checkpoint đang chạy không làm lệnh bền nhận `ERR_FULL` oan.
- Việc nhận lệnh bền được quyết khi lệnh bắt đầu chạy (ngay lúc nó tới, hoặc lúc nó được lấy khỏi hàng của một khoá), trước khi nối bản ghi và trước khi cấp LSN: PUT bền bắt đầu khi số rỗi không lớn hơn `RESERVE_PUT` thì nhận `ERR_FULL`; DELETE bền bắt đầu khi số rỗi không lớn hơn `RESERVE_DELETE` thì nhận `ERR_FULL`.
- D0 chỉ cần cấp segment khi số rỗi lớn hơn `RESERVE_CLEAN`; với hai ngưỡng trên điều đó luôn đúng. Nếu vẫn không cấp được thì lệnh nhận `ERR_FULL`.
- Dòng C không cấp được segment thì bản ghi đang được nhận bị bỏ (`ram_drop_no_space`); không lệnh nào phải chờ.
- Khi lệnh bền đang nhận `ERR_FULL`, việc thu hồi vẫn chạy theo đúng các điều kiện ở mục 11.3, 12.1 và 14.1. Không có chế độ thu hồi riêng cho lúc này.

### 7.3 Trạng thái segment

```
D0:       Free ─▶ Reserved ─▶ Open ─▶ Sealed ─▶ PendingFree ─▶ Free
D1, D2:   Free ─▶ Open ─▶ Sealed ─▶ PendingFree ─▶ Free
CKPT:     Free ─▶ Reserved ─▶ Open ─▶ Sealed ─▶ Free
C0..C7:   Free ─▶ Open ─▶ Sealed ─▶ Free
```

- `Reserved`: segment D0 hoặc CKPT kế tiếp đã đặt trước.
- `PendingFree` chỉ áp cho segment D0, D1, D2: segment đã dọn xong nhưng chưa được dùng lại, chờ checkpoint kế tiếp (mục 12.4).
- Segment CKPT về `Free` khi checkpoint kế tiếp có hiệu lực, hoặc khi checkpoint của nó bị huỷ (mục 12.3).
- Segment bền bị cách ly ở lại `Sealed` với `bad = true` (mục 7.4).
- Mỗi lần một segment SSD chuyển về `Free`, lõi phát `Trim` cho cả segment. Khi trả nhiều segment liền nhau trong cùng một bước (lúc khôi phục, lúc checkpoint có hiệu lực), các dải liền nhau theo `seg_id` tăng dần được gộp thành một `Trim`.
- Segment không được chuyển về `Free` khi còn `Write` đang bay vào nó hoặc còn `Read` của việc nền đang đọc nó. Mục I/O ghi segment nhớ `seg_seq`; một `WriteDone` hay `ReadDone` về cho segment đã mang `seg_seq` khác bị bỏ qua.

### 7.4 Thu hồi một segment có bản ghi hỏng

Trước khi duyệt một segment vừa đọc từ SSD, việc nền đặt về 0 mọi byte của bộ đệm từ `fill` của segment trở đi. Phần đó có thể còn nội dung của lần dùng trước, khi một `Trim` không có tác dụng (mục 16) hoặc mất theo một lần mất điện.

Thu hồi một segment đã đóng (hết hạn hoặc đẩy một segment cache, dọn một segment bền) cần tìm mọi ô còn trỏ vào nó, bằng cách duyệt bản ghi của nó. Quy tắc duyệt ở `formats.md` mục 7.4 dừng ở bản ghi không hợp lệ đầu tiên, và sau đó ranh giới các bản ghi không còn biết.

**Segment cache.** Việc duyệt là đủ khi số bản ghi đã thăm bằng `rec_total` của segment. Số bản ghi đã thăm nhỏ hơn `rec_total` (kể cả khi lượt duyệt tới hết segment mà không gặp bản ghi hỏng nào) hoặc `ReadDone` mang lỗi thì đọc lại đúng một lần (mục 18) và duyệt lại từ offset 64 trên bộ đệm mới, đếm lại từ đầu. Bản ghi đã xử lý ở lượt trước không còn ô trỏ vào nên bị bỏ qua. Vẫn thiếu sau khi đã đọc lại: gọi `remove_where` gỡ mọi ô nhóm cache có mã segment trong địa chỉ bằng segment này, rồi mới trả segment. Ô có khoá đang bị giữ thì chờ khoá nhả rồi mới gỡ (mục 6.3). Bộ đếm: `err_corrupt` tăng nếu nguyên nhân là dữ liệu không hợp lệ, `err_read` tăng nếu là `ReadDone` mang lỗi.

**Segment bền (D0, D1, D2).** Phần rách còn sót của một lô bị mất nằm lại vĩnh viễn trong segment D0 (luật ở `formats.md` mục 7.6 nhảy qua nó), nên bộ dọn không được dừng ở bản ghi không hợp lệ đầu tiên:

1. Bộ dọn duyệt khoan dung: gặp bản ghi không hợp lệ tại vị trí `p` thì đặt `p = (p / BLOCK + 1) × BLOCK` và duyệt tiếp, cho tới hết segment. Mọi bản ghi hợp lệ tìm được đều được xét sống chết theo địa chỉ như thường. Bản ghi cũ còn sót không có ô nào trỏ tới nên bị coi là chết. Hai thứ được tính là vùng không hợp lệ: một bản ghi không hợp lệ theo `formats.md` mục 6; và `total_len = 0` tại `p` trong khi các byte từ `p` tới hết khối không toàn byte 0. Loại thứ hai phải được kiểm riêng: một lần đọc lật bit có thể biến `total_len` từ 2048 thành 0, và quy tắc duyệt ở `formats.md` mục 7.4 (hàm `walk_segment`) nhảy qua chỗ đó mà không báo gì. Bỏ phép kiểm này thì một bản ghi còn sống bị coi như không có, segment bị trả, và dữ liệu bền mất.
2. Lượt duyệt không gặp vùng không hợp lệ nào: segment sang `PendingFree` như ở mục 14.3.
3. Lượt duyệt đã gặp ít nhất một vùng không hợp lệ: trước khi đưa segment sang `PendingFree`, bộ dọn quét chỉ mục và các bản sao nóng để tìm mọi ô và mọi `home` còn trỏ vào segment này. Không còn tham chiếu nào: segment sạch, sang `PendingFree`.
4. Còn tham chiếu: cứu từng bản ghi theo đúng địa chỉ trong ô hoặc trong `home`. Kiểm bản ghi tại địa chỉ đó theo `formats.md` mục 6; hợp lệ thì chép đi và sửa ô hoặc `home` như bước 6 của mục 14.3. Tham chiếu thuộc một khoá đang bị giữ thì chờ khoá nhả (mục 6.3).
5. Một tham chiếu trỏ tới bản ghi không hợp lệ: đọc lại segment đúng một lần rồi kiểm lại. Vẫn không hợp lệ thì **cách ly** segment: nó giữ trạng thái `Sealed` với `bad = true`, không bao giờ được chọn dọn nữa; các bản ghi đã chép giữ nguyên kết quả; các ô còn trỏ vào nó giữ nguyên; `clean_quarantined` và `err_corrupt` tăng.
6. `ReadDone` của lần đọc segment vẫn mang lỗi sau khi đã đọc lại: không dọn segment ở lượt này; `err_read` tăng.

`bad` không nằm trong checkpoint. Sau một lần mở lại, segment bị cách ly có `bad = false` (mục 13.5) và sẽ bị cách ly lần nữa nếu bộ dọn gặp lại đúng lỗi đó.

## 8. RAM

Hiện thực: chặng 2 (vùng mới, vùng nóng), chặng 4 (đẩy ảnh của segment D0, bản sao nóng), chặng 5 (các dòng "kho có SSD").

### 8.1 Ngân sách

`ram_segs` là số segment RAM tối đa cho ảnh bản ghi, lấy từ cấu hình. Nó không nhỏ hơn `RAM_SEGS_MIN` với shard thuần RAM và `RAM_SEGS_MIN_SSD` với shard có SSD (mục 4.1). Nó gồm:

- **Vùng mới:** hàng FIFO các segment đã đóng. Chứa segment `RAM_NEW` và ảnh của segment D0 đã bền. Hạn mức: `max(1, ram_segs × NEW_AREA_PCT / 100)` segment (chia nguyên).
- **Vùng nóng:** hàng FIFO các segment `RAM_HOT` đã đóng. Hạn mức: phần còn lại.
- **Bộ đệm đang mở:** một `RAM_NEW`, một `RAM_HOT`, một D0, và từ các chặng sau mỗi dòng SSD đang hoạt động một cái.

Cách đếm (INV-15):

- `ram_segs` đếm: segment `RAM_NEW` và `RAM_HOT` (đang mở và trong hàng), ảnh của segment D0 (đang mở và chưa bị đẩy), bộ đệm đang mở của các dòng C, D1, D2. Ảnh của một segment dòng C, D1, D2 đã đóng mà chưa ghi xong vẫn được đếm cho tới khi ảnh bị bỏ.
- Không tính vào `ram_segs` và INV-15 (phần cố định ngoài ngân sách, mỗi shard tối đa một cái mỗi loại): bộ đệm dựng segment CKPT, bộ đệm đọc của việc thu hồi segment cache, bộ đệm đọc của bộ dọn, bộ đệm đọc lúc khởi động.
- Một dòng SSD mở segment mới cần cả một segment SSD rỗi (mục 7.2) lẫn một segment RAM rỗi cho ảnh, trừ dòng CKPT. Thiếu một trong hai là không cấp được.

Việc đẩy:

- Khi số segment RAM rỗi xuống dưới `RAM_FREE_MIN`, việc đẩy chạy: lấy đầu hàng của vùng mới nếu vùng mới vượt hạn mức, ngược lại lấy đầu hàng của vùng nóng. Hàng được chọn để đẩy mà rỗng thì lấy hàng kia.
- Không cấp được chỗ đích trong RAM thì bản ghi được xử lý như có `freq = 0`: bản ghi cache được nhận xuống SSD nếu đủ điều kiện, không thì bị bỏ; bản sao nóng thì ô về `home`; GET nguội thì không tạo bản chép trong RAM.
- Số segment RAM rỗi bằng 0 mà cả hai hàng đều không có segment nào giải phóng được: đóng và ghi sớm bộ đệm dòng C có `fill` lớn nhất (bằng nhau thì dòng có mã nhỏ hơn). `Write` phủ `[0, round_up(fill, BLOCK))`; segment thành `Sealed` với `fill` hiện có, và ảnh bị bỏ khi `WriteDone` về như ở mục 11.1 bước 4.
- Ở chặng 3 (chưa có đường đọc SSD), bộ đẩy bỏ qua ảnh D0 trong hàng vùng mới.
- Đẩy khẩn: khi một lệnh không cấp được segment RAM, lõi đẩy trọn một segment ngay trong `handle` rồi thử lại một lần. Nếu việc đẩy theo `tick` đang dở một segment thì đẩy khẩn làm tiếp chính segment đó tới hết rồi mới xét segment kế trong hàng. Segment còn bản ghi có khoá đang bị giữ thì bị bỏ qua, và đẩy khẩn thử segment kế trong hàng. Không giải phóng được segment nào thì lệnh nhận `ERR_FULL`.

### 8.2 Bộ đếm đọc

- Bản ghi mới ghi có `freq = 0`. Nếu băm của key có trong bộ lọc "vừa bị bỏ" thì `freq = 1`.
- Mỗi lần GET trúng, `freq` tăng 1, tối đa `FREQ_MAX`.
- Bản ghi được chép sang nơi khác nhận `freq` theo bảng ở 8.3 và 8.4.
- `replace` giữ nguyên `freq` cũ của ô, nên lệnh ghi phải đặt lại: PUT nhóm cache đặt theo gạch đầu dòng thứ nhất (mục 9.2); bước cài đặt của lệnh bền đặt `freq` bằng 0 (mục 9.3).

### 8.3 Đẩy một segment khỏi vùng mới

Duyệt bản ghi theo `formats.md` mục 7.4. Với mỗi bản ghi, tra chỉ mục. Bản ghi còn sống khi có ô trỏ đúng địa chỉ của nó.

**Segment `RAM_NEW`** (bản ghi cache, chưa có trên SSD):

| Điều kiện, xét từ trên xuống | Xử lý |
|---|---|
| Còn sống và khoá của nó đang bị giữ | Để lại; segment chưa được giải phóng, xét lại ở tick sau |
| Không còn sống | Bỏ qua |
| Đã hết hạn | Gỡ ô |
| `freq = 0` | Gỡ ô, ghi băm vào bộ lọc "vừa bị bỏ" |
| `freq >= 2` | Chép sang vùng nóng, `freq` mới bằng 1 |
| `freq = 1`, kho có SSD, hạn còn lại từ `MIN_SSD_TTL` hoặc không hạn | Nhận xuống dòng cache theo lớp TTL, `freq` mới bằng 0 (mục 11) |
| `freq = 1`, các trường hợp còn lại | Gỡ ô, ghi băm vào bộ lọc |

Bản ghi có `freq >= 2` mà không cấp được segment `RAM_HOT` thì được xử lý theo hai dòng cuối của bảng ở mục 8.4.

**Ảnh của segment D0** (bản ghi bền, đã có trên SSD):

| Điều kiện, xét từ trên xuống | Xử lý |
|---|---|
| Còn sống và khoá của nó đang bị giữ | Để lại; segment chưa được giải phóng, xét lại ở tick sau |
| Còn sống và `freq >= 2` | Chép sang vùng nóng làm bản sao nóng: bật cờ bản sao, `home` là địa chỉ hiện tại, `freq` mới bằng 1. Ô trỏ sang bản sao |
| Còn lại | Không làm gì |

Sau đó bỏ ảnh. Segment D0 vẫn nằm trên SSD; các ô trỏ vào nó giờ là ô nguội. Ảnh của segment D0 có thể chứa phần rách còn sót sau một lần crash; việc duyệt nhảy qua nó như ở mục 7.4.

Ở chặng 3 ảnh D0 không được đẩy (mục 8.1). RAM hết chỗ thì PUT bền nhận `ERR_FULL`.

### 8.4 Đẩy một segment khỏi vùng nóng

| Điều kiện, xét từ trên xuống | Xử lý |
|---|---|
| Còn sống và khoá của nó đang bị giữ | Để lại; segment chưa được giải phóng, xét lại ở tick sau |
| Không còn sống | Bỏ qua |
| Đã hết hạn | Gỡ ô |
| `freq >= 1` | Chép sang segment `RAM_HOT` đang mở, `freq` giảm 1, giữ nguyên `home` |
| `freq = 0`, là bản sao nóng | Trỏ ô về `home`, `freq` bằng 0. `span` được tính lại cho bản gốc: `span_of(offset của home, total_len của bản sao − 8)`. Không ghi gì |
| `freq = 0`, bản ghi cache, kho có SSD, hạn còn lại từ `MIN_SSD_TTL` hoặc không hạn | Nhận xuống dòng cache theo lớp TTL (mục 11) |
| `freq = 0`, còn lại | Gỡ ô, ghi băm vào bộ lọc |

- Dòng "`freq = 0`, là bản sao nóng" chỉ gặp ở nhóm bền: nhóm cache không có bản sao nóng (mục 9.1 bước 8).
- Bản sao nóng đã hết hạn bị gỡ ô thì bản gốc ở `home` của nó cũng không còn sống.
- Vì `freq` giảm mỗi lượt, một bản ghi không được đọc được chép lại tối đa ba lần; nó rời vùng nóng chậm nhất ở lượt đẩy thứ tư.

Bộ đếm của hai mục 8.3 và 8.4: gỡ ô vì hết hạn tăng `ram_drop_expired`; gỡ ô vì `freq` thấp hoặc vì kho không có SSD tăng `ram_drop_cold`; gỡ ô vì hạn còn lại dưới `MIN_SSD_TTL` tăng `ram_drop_short_ttl`; không cấp được segment cho dòng C tăng `ram_drop_no_space`; chép một bản ghi từ vùng mới sang vùng nóng tăng `ram_to_hot`; nhận xuống dòng C tăng `ram_to_ssd`.

### 8.5 Bộ lọc "vừa bị bỏ"

Mảng `GHOST_SLOTS` số `u32`. Vị trí: `hm % GHOST_SLOTS`. Giá trị lưu: `(tag << 16) | (hs)`, và 0 nghĩa là rỗng (nếu giá trị tính ra bằng 0 thì lưu 1). Ghi đè khi trùng vị trí. Trúng khi giá trị bằng nhau. Bộ lọc chỉ ảnh hưởng tới hiệu năng, không ảnh hưởng tới tính đúng.

## 9. Đường đi của từng thao tác

Mọi thao tác bắt đầu bằng: kiểm giới hạn độ dài, tính băm, kiểm shard, kiểm khoá theo key.

Hạn: `expire_at` của một lệnh PUT tính từ thời gian của kho lúc request tới shard (mục 4.1, 6.3): `wall + ttl_s` với phép cộng bão hoà khi `ttl_s > 0`, ngược lại 0. Một bản ghi hết hạn khi `expire_at` khác 0 và `expire_at <= wall` tại lúc xét. GET xét hạn trong chính lần `handle` phát `Reply`.

### 9.1 GET (chặng 2; phần nguội ở chặng 4)

1. Lấy các ô ứng viên.
2. Với mỗi ứng viên có bản ghi trong RAM: so key. Khớp thì: nếu hết hạn, gỡ ô và trả `NOT_FOUND`; ngược lại tăng `freq` và trả value.
3. Không ứng viên nào trong RAM khớp, và không còn ứng viên nguội: trả `NOT_FOUND`.
4. Còn ứng viên nguội: giữ khoá, phát `Read` cho ứng viên nguội đầu tiên theo thứ tự duyệt và ghi nhớ địa chỉ của nó (`cur`). Độ dài đọc là `(span + 1) * BLOCK`, bắt đầu ở khối chứa bản ghi.
5. Khi `ReadDone` về, ô ứng viên chắc chắn còn nguyên (mục 6.3).
6. Kiểm bản ghi theo `formats.md` mục 6. Bản ghi hỏng hoặc `ReadDone` mang lỗi: đọc lại ứng viên đó đúng một lần (mục 18). Lần đọc lại vẫn hỏng: nhóm cache thì gỡ ô và coi như không khớp; nhóm bền thì giữ nguyên ô, coi như không khớp, và ghi nhớ rằng thao tác đã gặp một ứng viên hỏng.
7. So key (mục 6.2). Không khớp thì sang ứng viên nguội kế tiếp, tức ứng viên nguội đầu tiên đứng sau ô có địa chỉ `cur` theo thứ tự duyệt, rồi phát `Read` cho nó như ở bước 4. Ở nhánh gỡ ô của bước 6, ứng viên kế tiếp được xác định trước khi gỡ. Hết ứng viên: GET nhóm bền đã gặp ứng viên hỏng thì trả `ERR_CORRUPT`, ngược lại trả `NOT_FOUND`; nhả khoá.
8. Khớp: xét hạn như bước 2. Tăng `freq`. Nếu `freq` sau khi tăng từ 2 trở lên thì bản ghi được chép vào vùng nóng:
   - Bản ghi bền được chép thành bản sao nóng: bật cờ bản sao, `home` là địa chỉ trên SSD. Ô trỏ sang bản sao, `freq` bằng 1.
   - Bản ghi cache được chép như một bản ghi cache thường (không có cờ bản sao, không có `home`). Ô trỏ sang bản mới với `freq` bằng 1. Bản trên SSD thành rác.
   - Không cấp được segment `RAM_HOT` thì không chép; ô giữ nguyên địa chỉ (mục 8.1).
9. Trả value, nhả khoá.

### 9.2 PUT nhóm cache (chặng 2)

PUT bị từ chối không để lại dấu vết (D-22), nên mọi thứ có thể từ chối nó chạy trước khi trạng thái đổi.

1. Chỉ đọc: tìm ô cũ của chính key trong các ứng viên; xem segment `RAM_NEW` đang mở, hoặc một segment RAM rỗi, có đủ chỗ cho bản ghi không. Không đủ thì tìm segment mà đẩy khẩn (mục 8.1) sẽ giải phóng; không có segment nào thì trả `ERR_FULL`.
2. Key chưa có ô thì chèn một ô với địa chỉ giữ chỗ (một địa chỉ không bản ghi nào bắt đầu ở đó). `IndexFull` thì trả `ERR_FULL`.
3. Chạy đẩy khẩn nếu bước 1 cần. Nối bản ghi vào segment `RAM_NEW` đang mở. Đầy thì đóng nó, đưa vào hàng vùng mới, mở segment mới.
4. Duyệt ứng viên theo bảng 6.2. Ô cũ của chính key (nếu thấy trong RAM) bị thay bằng địa chỉ mới. Mọi ô cache nguội cùng tag bị gỡ. Ô giữ chỗ nhận địa chỉ mới. Đẩy khẩn vừa gỡ ô cũ của chính key thì chèn ô mới; việc gỡ đó đã để lại chỗ trong chuỗi. Đặt `freq` của ô theo mục 8.2 (0, hoặc 1 nếu trúng bộ lọc).
5. Trả `OK`.

Không có I/O.

### 9.3 PUT nhóm bền (chặng 3; phần đọc xác minh ở chặng 4)

1. Kiểm ngưỡng nhận lệnh (mục 7.2). Giữ khoá. Nối bản ghi vào đuôi D0 (mục 10); LSN chỉ được cấp khi nối thành công. Không nối được thì trả `ERR_FULL` và nhả khoá.
2. Xác minh: duyệt ứng viên nhóm bền. Ứng viên trong RAM thì so key ngay. Ứng viên nguội thì phát `Read` cho từng cái. Kết quả là "bản cũ ở địa chỉ X" hoặc "không có bản cũ".
3. Chờ cả hai: commit phủ LSN của bản ghi, và xác minh xong.
4. Cài đặt: có bản cũ thì `replace` ô của nó sang địa chỉ mới; không có thì `insert`. `freq` của ô bằng 0. Ô của bản cũ chắc chắn còn trỏ đúng địa chỉ đã xác minh (mục 6.3). Nếu bản cũ là bản sao nóng thì bản gốc ở `home` của nó chết theo, và `rec_live` của segment chứa bản gốc giảm.
5. Ghi LSN vào tập đã cài đặt (mục 12.2; mốc cài đặt: từ chặng 6). Trả `OK`. Nhả khoá.

Ô nhóm bền chỉ được tạo ở bước 4, tức là sau khi bản ghi đã bền (INV-18).

Lần đọc xác minh hỏng (bản ghi không hợp lệ hoặc `ReadDone` mang lỗi) được đọc lại đúng một lần (mục 18). Lần đọc lại vẫn hỏng thì ứng viên đó được coi là bản cũ của key: nó sẽ bị thay hoặc gỡ, và lệnh vẫn trả `OK`. Thao tác chỉ ghi nhớ một địa chỉ bản cũ (`found`), theo ba quy tắc:

- Ứng viên khớp key luôn là `found`.
- Ứng viên hỏng là `found` khi `found` còn trống.
- Ứng viên hỏng không được làm `found` (vì `found` đã có), hoặc phải nhường `found` cho một ứng viên khớp key, thì bị gỡ ô ngay. Thao tác đang giữ khoá nên được phép gỡ ô thuộc khoá (mục 6.3).

### 9.4 DELETE

**Nhóm cache (chặng 2):** gỡ ô của key nếu thấy trong RAM, gỡ mọi ô cache nguội cùng tag. Trả `OK`. Không ghi gì.

**Nhóm bền (chặng 3, 4):** như PUT bền, với bản ghi xoá (`flags` bit 1, không có value). Ngưỡng nhận lệnh ở bước 1 là `RESERVE_DELETE` (mục 7.2). Ở bước cài đặt: có bản cũ thì `remove`, không thì không làm gì. Ngoài trường hợp `ERR_FULL` ở bước 1, DELETE bền trả `OK` dù key có tồn tại hay không.

### 9.5 Bảng thao tác đang chờ

Hiện thực: chặng 3 (`GetCold` và các lần đọc từ chặng 4).

```rust
enum Pending {
    Queued   { conn, req_id, op, arrived: Time },                       // đang xếp hàng sau một khoá
    GetCold  { conn, req_id, probe, key, cur: Addr, reread: bool, bad_seen: bool, arrived: Time },
    WriteDur { conn, req_id, probe, key, is_delete, lsn, new_addr, verify: Verify, committed: bool, arrived: Time },
    Replay   { probe, key, is_delete, lsn, new_addr, verify: Verify },  // chỉ khi khôi phục
}
enum Verify { Pending { waiting: u32, found: Option<Addr> }, Done { old: Option<Addr> } }
```

- Bảng là một slab: `Vec<Option<Pending>>` kèm danh sách chỉ số rỗi. `OpId` là chỉ số 32 bit cộng số thế hệ 32 bit.
- `arrived` là `Time` lúc request tới shard. Hạn của PUT tính từ đó (mục 6.3).
- `GetCold`: `cur` là địa chỉ ứng viên nguội đang được đọc. Ứng viên kế tiếp là ứng viên nguội đầu tiên đứng sau ô có địa chỉ `cur` theo thứ tự duyệt. `reread` ghi nhận đã đọc lại một lần cho ứng viên hiện tại. `bad_seen` ghi nhận thao tác đã gặp một ứng viên vẫn hỏng sau khi đọc lại (mục 9.1 bước 6, 7).
- `Verify`: `waiting` là số `Read` xác minh chưa về; `found` là địa chỉ bản cũ tìm được tới lúc này (mục 9.3); `old` là kết quả cuối, dùng ở bước cài đặt.
- `Replay` đi qua cùng bước xác minh và cài đặt, không có bước commit và không trả lời ai. Bản ghi đã hết hạn được áp dụng như một bản ghi xoá (mục 13.2).
- Kết quả xác minh và `cur` còn đúng cho tới khi thao tác chạy tiếp, nhờ quy tắc ở mục 6.3 (INV-24).
- Bảng I/O đang chờ (`IoTable`, module `io`) cũng là slab. Mỗi mục ghi mục đích (`IoPurpose`): ghi commit, sync commit, đọc khi khởi động, ghi và sync superblock, đọc cho GET, đọc xác minh, ghi segment, đọc cho việc nền, ghi và sync checkpoint.
- Mục I/O của một lần đọc xác minh ghi địa chỉ ứng viên và việc nó có phải lần đọc lại hay không.
- Khi `ConnClosed` tới, thao tác đang chờ của kết nối đó vẫn chạy tới cùng. Chỉ có `Reply` bị bỏ.

## 10. Commit log D0

Hiện thực: chặng 3.

### 10.1 Nối bản ghi

- Segment D0 đang mở có ảnh `Mutable`. Phần đầu segment được ghi vào ảnh lúc mở: `next_seg` đã đặt trước, `chain_seq` bằng `chain_seq` của segment D0 trước cộng 1 (segment D0 đầu tiên của kho là 1), `epoch` hiện tại.
- Phần đầu của mọi segment D0, kể cả segment đầu tiên của kho, xuống đĩa cùng lần commit đầu tiên vào segment đó.
- Bản ghi nối tại `fill` và mang `epoch` hiện tại. LSN chỉ được cấp khi nối thành công.
- Nếu `fill + total_len > SEG_SIZE` thì đóng segment hiện tại, chuyển sang segment đã đặt trước, đặt trước segment kế tiếp nữa, rồi nối ở offset 64.
- Mở segment đã đặt trước mà không đặt trước được segment kế tiếp thì không mở: segment hiện tại giữ nguyên, bản ghi không được nối, và lệnh nhận `ERR_FULL`.
- Khi D0 chưa có segment đang mở (kho vừa tạo, hoặc sau một lần mở kho mà segment chứa đuôi chưa có phần đầu hợp lệ, mục 13.2), segment sẽ nhận bản ghi kế tiếp đang ở trạng thái `Reserved`. Lần nối đầu tiên mở nó theo đúng các quy tắc trên.
- Epoch của bản ghi: bản ghi bền mới mang `epoch` của lần chạy hiện tại. Bản ghi cache ghi `epoch` hiện tại. Bản chép của bộ dọn giữ nguyên `epoch` gốc.

### 10.2 Một lần commit

Mỗi shard chỉ có một commit đang chạy tại một thời điểm.

1. Điều kiện bắt đầu: không có commit đang chạy, và có ít nhất một bản ghi chưa nộp.
2. Với mỗi segment có byte chưa nộp: chép đoạn `[flushed, round_up(fill, BLOCK))` sang một bộ đệm mới, phát `Write`. Đặt `flushed` bằng đầu trên của đoạn. Với segment đang mở, đặt luôn `fill = flushed`, tức là bản ghi kế tiếp bắt đầu ở một khối mới.
3. Ghi nhớ LSN cuối của lô.
4. Khi mọi `WriteDone` của lô về: phát `Sync`.
5. Khi `SyncDone` về: `durable_lsn` bằng LSN cuối của lô; `durable` của các segment bằng `flushed` lúc nộp. Đánh dấu "đã commit" cho mọi thao tác có LSN không lớn hơn `durable_lsn`. Nếu còn bản ghi chưa nộp thì bắt đầu commit kế tiếp ngay.

Bất kỳ lỗi nào ở bước 4 hoặc 5: phát `Fatal`.

Ba điều suy ra từ bước 1 và 2:

- Trong một lần chạy, một khối đã nộp không bao giờ được nộp lại (INV-10). Phần đệm cuối lô là byte 0, và trình duyệt segment nhảy qua nó.
- Bản ghi đầu tiên của mỗi lô nằm ở đầu một khối, hoặc ở offset 64 của một segment vừa mở. Luật chạy lại ở `formats.md` mục 7.6 dựa vào điều này.
- Lô lớn dần theo tải: bản ghi tới trong lúc một commit đang chạy sẽ vào lô kế tiếp.

### 10.3 Sau khi một segment D0 đã bền hết

Ảnh chuyển sang `Frozen` và vào cuối hàng vùng mới. Ở chặng 3 ảnh nằm trong hàng nhưng không bị đẩy (mục 8.1).

## 11. Dòng cache trên SSD

Hiện thực: chặng 5.

### 11.1 Nhận vào

Việc đẩy khỏi RAM (mục 8.3, 8.4) quyết định bản ghi nào được nhận. Khi nhận:

1. Tính hạn còn lại, chọn dòng theo `formats.md` mục 7.3.
2. Nối bản ghi vào bộ đệm của segment đang mở của dòng đó. Chưa có thì cấp một segment (mục 7.2, 8.1). Không cấp được thì bỏ bản ghi: gỡ ô và ghi băm vào bộ lọc "vừa bị bỏ", như dòng cuối của bảng ở mục 8.3; `ram_drop_no_space` tăng.
3. Cập nhật ô sang địa chỉ mới, `freq` bằng 0. Cập nhật `max_expire` của segment.
4. Bộ đệm đầy: đóng segment, chuyển ảnh sang `Frozen`, phát một `Write` cho cả segment. Không fsync. Ảnh ở lại RAM tới khi `WriteDone` về, sau đó bị bỏ.

Bản ghi trong bộ đệm chưa ghi vẫn đọc được từ RAM. Mất nó khi crash là được phép.

### 11.2 Hết hạn

Segment đã đóng của C0 đến C6 có `max_expire <= wall` thì hết hạn. Nó được xử lý ngay trong `tick`, không chờ thiếu chỗ SSD (mục 15).

- Segment dòng C chỉ được xét hết hạn hoặc bị đẩy sau khi `WriteDone` của nó đã về. Khi đó ảnh đã bị bỏ, nên việc duyệt luôn bắt đầu bằng một `Read` cả segment.
- Xử lý: đọc segment, duyệt bản ghi, gỡ mọi ô còn trỏ vào nó, rồi đưa segment về `Free` và phát `Trim` (mục 7.3). Không ghi byte nào. `cseg_freed_expired` tăng.
- Bản ghi còn sống mà khoá của nó đang bị giữ thì bị bỏ qua và được xét lại sau. Segment chỉ về `Free` sau khi mọi bản ghi như vậy đã được xử lý (mục 6.3).
- Việc duyệt là đủ khi số bản ghi đã thăm bằng `rec_total` của segment. Thiếu thì theo mục 7.4.

### 11.3 Đẩy khi thiếu chỗ

Khi số segment rỗi không lớn hơn `LOW_WATER`:

1. Xử lý hết các segment đã hết hạn.
2. Vẫn thiếu: lấy segment cache đã đóng có `seg_seq` nhỏ nhất trong mọi dòng C. Đọc nó. Bản ghi còn sống, chưa hết hạn, có `freq >= 1` được chép sang segment đang mở của dòng tương ứng với hạn còn lại hiện tại, `freq` giảm 1. Hạn còn lại dưới `MIN_SSD_TTL`: không chép, gỡ ô. Dừng chép khi lượng chép đạt `REINSERT_MAX_PCT` phần trăm của segment. Mọi ô còn lại trỏ vào segment bị gỡ. Segment về `Free`, kèm `Trim`. `cseg_freed_evicted` tăng; `cseg_reinsert_bytes` tăng theo số byte đã chép.
3. Lặp tới khi số segment rỗi vượt `LOW_WATER + LOW_WATER_SLACK`, hoặc không còn segment cache đã đóng nào.

- Số segment rỗi ở mục này không tính segment `PendingFree`: chúng chỉ dùng lại được sau checkpoint kế tiếp.
- Dòng đích không cấp được segment (mục 7.2) thì bản ghi không được chép và ô của nó bị gỡ.
- Quy tắc về khoá và về số bản ghi đã thăm ở mục 11.2 áp nguyên cho bước 2.

## 12. Checkpoint

Hiện thực: chặng 6. Bước 1 của mục 12.3, tập được trả, và điều kiện thứ tư của mục 12.1 có hiệu lực từ chặng 7. Định dạng: `formats.md` mục 9.

### 12.1 Khi nào

Một checkpoint được kích hoạt khi một trong bốn điều kiện sau đúng:

1. D0 đã ghi thêm `ckpt_d0_bytes` kể từ checkpoint trước.
2. Đã quá `ckpt_max_interval_s` kể từ checkpoint trước và D0 có thay đổi.
3. Tắt êm.
4. Từ chặng 7, thiếu chỗ. Gọi `r` là số segment rỗi (tính như ở mục 7.2), `p` là số segment `PendingFree`, `d` là phần đệm (mục 7.2). Điều kiện này đúng khi một trong bốn dòng sau đúng:

| Dòng | Số rỗi | Vế còn lại |
|---|---|---|
| a | Bất kỳ | `p >= d` |
| b | `r <= RESERVE_PUT + d / CKPT_FREE_DIV` | `p >= d / CKPT_YIELD_DIV` |
| c | `r <= RESERVE_PUT` | `p >= d / CKPT_URGENT_DIV` |
| d | `r <= RESERVE_PUT + d / CKPT_FREE_DIV` | Bộ dọn không tiến được, và hoặc `p >= 1`, hoặc có segment bền `Sealed` chưa đủ điều kiện dọn chỉ vì `last_lsn` lớn hơn `ckpt_lsn` |

- `ckpt_d0_bytes` và `ckpt_max_interval_s` lấy từ `ShardConfig`; mặc định là `CKPT_D0_BYTES` và `CKPT_MAX_INTERVAL_S`.
- Các phép chia ở điều kiện 4 là chia nguyên. "Bộ dọn không tiến được" nghĩa là ở lượt thử gần nhất (bước 5 của mục 15) nó không chọn được segment nào để dọn (mục 14.1, 14.2), hoặc phải dừng giữa một segment vì dòng đích không cấp được segment. "Chưa đủ điều kiện dọn chỉ vì `last_lsn`" nghĩa là segment thoả mọi điều kiện khác ở mục 14.2.
- Dòng b và c đòi một số segment `PendingFree` tối thiểu, vì mỗi checkpoint ghi lại cả chỉ mục (D-12). Chạy checkpoint chỉ để trả một hai segment làm lượng ghi tăng nhiều lần. Dòng a cần cho lúc hai nhóm cùng chạy: việc đẩy segment cache giữ số rỗi quanh `LOW_WATER`, nên dòng b và c không đúng, trong khi `PendingFree` vẫn tích lại.
- Nếu chỉ có lệnh nhóm cache thì không có checkpoint định kỳ nào.
- `Shutdown` tới khi một checkpoint định kỳ đang chạy: để nó xong rồi mới chạy checkpoint tắt êm.

### 12.2 Mốc cài đặt

Các thao tác bền cài đặt không theo đúng thứ tự LSN, vì lần đọc xác minh về lúc nào tuỳ ý.

- `installed`: `BTreeSet<Lsn>` các LSN đã cài đặt mà lớn hơn mốc.
- `install_mark`: LSN lớn nhất sao cho mọi LSN không lớn hơn nó đều đã cài đặt. Sau mỗi lần cài đặt, đẩy mốc lên chừng nào LSN kế tiếp còn nằm trong `installed`.
- Lõi giữ thêm một `BTreeMap<Lsn, Addr>` các LSN đã cấp mà chưa cài đặt, mỗi LSN kèm địa chỉ bản ghi của nó. Phần tử nhỏ nhất của bảng, nếu có, luôn là LSN `install_mark + 1`.
- Luôn có `ckpt_lsn <= install_mark <= durable_lsn < next_lsn` (INV-11).

### 12.3 Các bước

Checkpoint chạy rải qua nhiều `tick`. Trong lúc nó chạy, bộ dọn nghỉ.

1. Chờ D1 và D2 ghi và fsync xong mọi byte đã nối vào chúng (từ chặng 7). `Sync` của bước này chỉ được phát khi mọi `WriteDone` của D1 và D2 đã về.
2. Ghi nhớ `ckpt_lsn = install_mark`. Ghi nhớ điểm chạy lại: địa chỉ của phần tử nhỏ nhất trong bảng các LSN chưa cài đặt (mục 12.2), tức bản ghi có LSN bằng `ckpt_lsn + 1`. Bảng rỗng thì điểm chạy lại là đuôi D0: `fill` của segment D0 đang mở; hoặc offset 64 của segment `Reserved` sẽ nhận bản ghi kế tiếp khi `fill` bằng `SEG_SIZE` hoặc khi D0 chưa có segment đang mở (mục 10.1). Ghi nhớ `replay_chain_seq`: `chain_seq` của segment chứa điểm chạy lại.
3. Ghi nhớ danh sách segment đang `PendingFree` tại thời điểm này. Gọi là tập được trả.
4. Chép chỉ mục theo trang chính, số trang tăng dần, mỗi `tick` tối đa `ckpt_pages_per_tick` trang chính. Một trang chính cùng toàn bộ ô tràn của 64 chuỗi bucket thuộc trang đó được chép trong một bước không bị chen (cùng một lần `tick`), bằng `export_page`. Áp ba quy tắc ghi ô ở `formats.md` mục 9.2 cho cả ô chính lẫn ô tràn, rồi nối mục loại 1 và các mục loại 2 của trang vào bộ đệm CKPT.
5. Nối các khúc bảng segment (mỗi khúc tối đa `CKPT_SEGTAB_MAX` mục), mục trạng thái, mục kết thúc.
6. Mỗi segment CKPT được ghi bằng đúng một `Write` phủ `[0, min(SEG_SIZE, round_up(fill + 16, BLOCK)))` từ một ảnh đã xoá trắng: lúc nó đầy, hoặc sau bước 5 với segment cuối. Khi mọi `WriteDone` của các segment CKPT đã về mới phát `Sync`.
7. Khi `SyncDone` về: ghi superblock mới trỏ tới checkpoint này, `clean = 0` (hoặc 1 nếu đang tắt êm). Khi `WriteDone` của superblock về mới phát `Sync`.
8. Khi `SyncDone` về: checkpoint có hiệu lực. Các segment CKPT của checkpoint trước và mọi segment trong tập được trả chuyển về `Free`, kèm `Trim` (mục 7.3).

Ở checkpoint định kỳ, `has_cache = 0`. Ở checkpoint tắt êm, `has_cache = 1`.

Chi tiết của từng bước:

- Bước 4 dùng hai hàm của chỉ mục, khai báo từ chặng 2. `n_main_pages = ceil(nbuckets / 64)`.

```rust
pub fn export_page(&self, page: u32, primary: &mut [u64; 512], overflow: &mut Vec<u64>);
pub fn import_page(&mut self, page: u32, primary: &[u64; 512], overflow: &[u64]);
```

- Bước 5, bảng segment: chỉ ghi segment SSD khác `Free`. Không ghi: segment CKPT của chính checkpoint này; segment CKPT của checkpoint trước; segment trong tập được trả (chúng rỗi khi checkpoint có hiệu lực).
- Bước 5, mục trạng thái: `next_lsn` và `next_seg_seq` lấy lúc ghi mục này; `epoch` là epoch của lần chạy; `wall_floor` là giá trị hiện tại.
- Bước 6: segment CKPT nối nhau qua `next_seg`, với `chain_seq` là 1, 2, 3… trong một checkpoint. Segment kế tiếp được đặt trước (`Reserved`) trước khi segment hiện tại được ghi, để `next_seg` trong phần đầu của nó đã đúng lúc ghi. Chỉ có một bộ đệm dựng segment CKPT (mục 8.1): nó đầy thì được ghi, và việc chép trang tạm nghỉ tới khi `WriteDone` của lần ghi đó về. Phần `+ 16` của vùng ghi bảo đảm 16 byte 0 ngay sau mục cuối cùng của segment nằm trong vùng đã ghi (quy tắc đọc ở `formats.md` mục 9.1).
- Bước 7: superblock mới mang `sb_seq` tăng 1, `ckpt_first_seg`, `ckpt_lsn`, `epoch` và `wall_floor` hiện tại.
- Huỷ: không cấp được segment CKPT thì checkpoint bị huỷ. `ckpt_aborted` tăng, các segment CKPT đã lấy cho nó về `Free` (kèm `Trim`, theo mục 7.3), kho chạy tiếp với checkpoint cũ và superblock không đổi. Lần thử kế tiếp bắt đầu ở một `tick` sau, khi một điều kiện ở mục 12.1 còn đúng.

Checkpoint này "mờ": các trang được chép ở những thời điểm khác nhau trong khi lệnh ghi vẫn chạy. Nó vẫn đúng vì hai điều. Một, mọi chuỗi bucket đều được chép sau bước 2 và mỗi chuỗi được chép trọn trong một bước, nên chuỗi nào cũng nhất quán và đã chứa hiệu lực của mọi LSN không lớn hơn `ckpt_lsn`; mỗi key chỉ thuộc đúng một chuỗi. Hai, khôi phục chạy lại **mọi** bản ghi có LSN lớn hơn `ckpt_lsn` theo đúng thứ tự, và việc áp dụng lại một chuỗi lệnh ghi theo thứ tự luôn đưa mỗi key về đúng trạng thái cuối, dù chuỗi đã chứa sẵn một phần của các lệnh đó hay chưa.

### 12.4 Vì sao phải chờ mới trả segment bền

Chỉ mục trong checkpoint bền gần nhất có thể còn trỏ vào một segment bền mà sau đó mọi bản ghi đã chết. Nếu crash, khôi phục nạp checkpoint ấy rồi chạy lại D0, và lúc chạy lại phải đọc chính các bản ghi cũ đó để so key. Vì vậy một segment bền chỉ được dùng lại sau khi có một checkpoint bền bắt đầu sau lúc segment vào `PendingFree` (INV-12).

Segment cache không cần chờ: sau crash mọi ô nhóm cache đều bị bỏ. Segment CKPT của checkpoint trước cũng không cần chờ thêm: nó về `Free` ngay khi checkpoint mới có hiệu lực (bước 8).

## 13. Khởi động, khôi phục, tắt êm

Hiện thực: chặng 3 (không có checkpoint), chặng 4 (đọc xác minh khi chạy lại), chặng 6 (đầy đủ).

### 13.1 Khởi động

1. Đọc hai superblock. Chọn bản hợp lệ có `sb_seq` lớn nhất. Không có bản nào thì `Fatal`.
2. Nếu `ckpt_first_seg` khác `NONE_U32`: đọc chuỗi segment CKPT, nạp các trang chỉ mục bằng `import_page`, bảng segment, mục trạng thái. Checkpoint không hợp lệ thì `Fatal`; không có đường lùi về checkpoint cũ hơn ở bản đầu.
3. Nếu không có checkpoint: chỉ mục rỗng, `ckpt_lsn` bằng 0, điểm chạy lại là offset 64 của `d0_first_seg`, `chain_seq` mong đợi là 1.
4. Nếu `clean = 1` và mục trạng thái có `has_cache = 1`: đi đường khởi động ấm (13.4). Ngược lại đi đường khôi phục sau crash (13.2).

- Mọi lần đọc lúc khởi động theo quy tắc đọc lại một lần ở mục 18.
- `wall_floor` lúc mở là giá trị lớn hơn giữa `wall_floor` của superblock được chọn và của mục trạng thái (mục 4.1).
- Epoch: epoch của lần chạy mới bằng `max(epoch trong superblock được chọn, epoch lớn nhất gặp khi chạy lại) + 1`. Nó được ghi vào superblock cuối của quá trình mở và fsync trước `Ready`. Mọi bản ghi của lần chạy này mang epoch đó (mục 10.1).

### 13.2 Khôi phục sau crash

1. Gỡ mọi ô nhóm cache khỏi chỉ mục vừa nạp, bằng `remove_where`.
2. Chạy lại D0 từ điểm chạy lại, theo luật ở `formats.md` mục 7.6. Mỗi segment được đọc bằng một `Read` 1 MiB.
3. Với mỗi bản ghi được nhận: áp dụng như bước xác minh và cài đặt của PUT hoặc DELETE bền (mục 9.3, 9.4), không có bước commit và không trả lời ai. Bản ghi đã hết hạn chỉ cần gỡ bản cũ nếu có. Nếu ô của key đã trỏ đúng địa chỉ của bản ghi đang áp dụng thì không đổi gì.
4. Các bản ghi được áp dụng qua bảng thao tác đang chờ với khoá theo key, nên thứ tự theo từng key được giữ. Số lần đọc xác minh chạy đồng thời tối đa `REPLAY_READS_MAX`.
5. Khi chuỗi kết thúc, xác định đuôi D0:
   - Có ít nhất một bản ghi được nhận: đuôi là bội kế tiếp của `BLOCK` sau bản ghi được nhận cuối cùng (nếu bản ghi kết thúc đúng ở bội của `BLOCK` thì là chính vị trí đó), trong segment `S` chứa bản ghi đó. `S` thành `Open` với `fill = flushed = durable = đuôi`. Segment đặt trước là `next_seg` trong phần đầu của `S`; nội dung đang có trên đĩa của segment đó bị bỏ qua và sẽ bị ghi đè.
   - Đuôi tính ra bằng đúng `SEG_SIZE`: `S` thành `Sealed`, và đuôi là offset 64 của segment đặt trước, đang ở `Reserved`, với `chain_seq` bằng của `S` cộng 1. D0 mở nó ở lần nối đầu tiên (mục 10.1).
   - Không bản ghi nào được nhận: đuôi là điểm chạy lại. Nếu phần đầu của segment đó hợp lệ (đúng `chain_seq` mong đợi) thì giữ nguyên phần đầu và `next_seg` của nó: segment thành `Open` với `fill` bằng đuôi, còn `flushed` và `durable` bằng bội của `BLOCK` lớn nhất không vượt đuôi. Nếu không hợp lệ thì segment được mở mới với `chain_seq` mong đợi, và phần đầu của nó sẽ xuống đĩa cùng commit đầu tiên: nó ở trạng thái `Reserved` cho tới lần nối đầu tiên (mục 10.1).
   - Ảnh của segment chứa đuôi lấy từ lần đọc khi chạy lại, và mọi byte của ảnh từ cuối bản ghi được nhận cuối cùng (hoặc từ đuôi, khi không bản ghi nào được nhận) tới hết segment được đặt về 0. Không làm vậy thì phần đệm của các commit sau mang theo byte cũ còn sót trên đĩa.
   - Khi segment chứa đuôi cũng là segment chạy lại, phần nằm trước điểm chạy lại không đi qua luật chạy lại, trong khi GET đọc thẳng từ ảnh. Vì vậy phần đó được duyệt từ offset 64 tới điểm chạy lại theo cách khoan dung ở mục 7.4 trước khi bộ đệm được giữ làm ảnh. Gặp vùng không hợp lệ thì đọc lại segment (vẫn theo giới hạn một lần đọc lại cho mỗi segment) và dùng bộ đệm mới. Vùng vẫn không hợp lệ sau khi đã đọc lại thường là vết rách còn sót của một lần crash trước: giữ nguyên, không `Fatal`, không tăng `err_corrupt`. Nếu có ô trỏ đúng vào đó thì áp dòng "ảnh dựng từ SSD" ở mục 18.
   - Sau crash, các khối từ đuôi D0 trở đi được phép ghi lại. INV-10 được kiểm trong từng lần chạy.
6. Dựng lại bảng segment theo mục 13.5.
7. `next_lsn` bằng LSN của bản ghi được nhận cuối cùng cộng 1, và `install_mark` bằng LSN đó (mốc cài đặt: từ chặng 6). Không bản ghi nào được nhận: `next_lsn = ckpt_lsn + 1` và `install_mark = ckpt_lsn`. `next_seg_seq` là giá trị lớn nhất giữa `next_seg_seq` trong mục trạng thái (hoặc 1) và `seg_seq` lớn nhất gặp trong mọi phần đầu segment đã đọc cộng 1.
8. Khi mọi bản ghi được nhận đã cài đặt: ghi superblock với `sb_seq` tăng 1, `clean = 0`, `epoch` mới (mục 13.1) và `wall_floor` hiện tại. Khi `WriteDone` của superblock về mới phát `Sync`. Chỉ sau `SyncDone` shard mới sang `Ready`.

Áp dụng lại một bản ghi đã có trong chỉ mục là vô hại: ô đã trỏ đúng địa chỉ đó thì không đổi gì. Khôi phục không ghi gì trước bước 8, nên crash giữa lúc khôi phục rồi khôi phục lại cho cùng kết quả.

Lỗi đọc khi chạy lại D0:

- Một lần đọc segment D0 được coi là hỏng khi `ReadDone` mang lỗi, hoặc khi việc duyệt gặp dữ liệu không hợp lệ mà không phải vùng trống: phần đầu segment không hợp lệ và không toàn byte 0, hoặc một bản ghi không hợp lệ theo `formats.md` mục 6 mà các byte từ vị trí của nó tới hết khối không toàn byte 0.
- Lần đọc hỏng được đọc lại đúng một lần; việc duyệt làm tiếp từ vị trí đó với bộ đệm mới. Mỗi segment được đọc lại nhiều nhất một lần.
- `ReadDone` vẫn mang lỗi sau khi đã đọc lại: `Fatal`. Dữ liệu vẫn không hợp lệ sau khi đã đọc lại: xử lý theo luật ở `formats.md` mục 7.6, như một bản ghi không được nhận hoặc một phần đầu không qua kiểm. Vết rách của lô cuối là bình thường, nên trường hợp này không tăng `err_corrupt`.
- Có dấu hiệu thiếu dữ liệu bền (`formats.md` mục 7.6, D-25): đọc lại segment mang dấu hiệu nếu nó chưa được đọc lại, và duyệt tiếp từ cuối bản ghi được nhận cuối cùng của nó. Vẫn còn dấu hiệu thì `Fatal`. Lúc đó chưa có gì được ghi và chưa có `Trim`, nên phần còn lại của log còn nguyên trên đĩa.
- Lần đọc xác minh khi chạy lại theo đúng quy tắc của lệnh bền (mục 9.3).

Ảnh khi chạy lại: bộ đệm đọc của việc chạy lại không tính vào `ram_segs` (mục 8.1), và mỗi lúc chỉ có một bộ đệm như vậy. Segment chứa đuôi lấy bộ đệm của nó làm ảnh. Ở chặng 3, mọi segment D0 đã chạy lại cũng được giữ làm ảnh, nên bước xác minh luôn so key trong RAM.

### 13.3 Tắt êm

1. Từ chối request mới bằng `ERR_SHUTTING_DOWN`. Request đã tới trước `Shutdown`, kể cả request đang xếp hàng sau một khoá, được làm xong và trả lời bình thường. Chờ mọi thao tác đang chờ xong.
2. Commit lần cuối. Nếu một checkpoint định kỳ đang chạy thì chờ nó xong.
3. Ghi mọi bộ đệm đang mở của dòng C xuống SSD, kể cả segment chưa đầy: mỗi bộ đệm một `Write` phủ `[0, round_up(fill, BLOCK))`. Chờ mọi `WriteDone` của dòng C trước khi sang bước 5. Từ bước này trở đi việc đẩy khỏi RAM không nhận thêm bản ghi nào xuống dòng C, và việc hết hạn, đẩy segment cache không chạy nữa.
4. Bản ghi cache chỉ nằm trong RAM bị bỏ. Quy tắc ghi ô của checkpoint tự lo việc này.
5. Chạy checkpoint với `has_cache = 1` và `clean = 1`.
6. Phát `Stopped`.

- `Shutdown` tới khi shard đang `Booting`: được ghi nhớ, và shard chuyển sang `Draining` ngay khi tới `Ready`.
- `Sync` của checkpoint ở bước 5 phủ luôn các `Write` của dòng C ở bước 3, vì chúng đã có `WriteDone` trước đó (mục 4.1).
- Việc hết hạn và đẩy segment cache phải nghỉ từ bước 3: nếu một segment cache bị trả sau khi chuỗi bucket của nó đã được chép, checkpoint có `has_cache = 1` sẽ giữ ô trỏ vào segment đã trả.
- Theo chặng: ở chặng 3 đến 5 chỉ có bước 1, 2 và 6 (mục 4.2).

### 13.4 Khởi động ấm

1. Dùng nguyên chỉ mục trong checkpoint. Không gỡ ô nhóm cache. Bảng segment được dựng theo mục 13.5.
2. Đọc segment D0 chứa điểm chạy lại để dựng ảnh của segment đang mở. Không chạy lại gì: sau tắt êm, điểm chạy lại trùng với đuôi D0, và đuôi được đặt như trường hợp "không bản ghi nào được nhận" ở mục 13.2 bước 5, kể cả việc đặt về 0 phần ảnh từ đuôi trở đi và việc kiểm phần ảnh nằm trước điểm chạy lại. Nếu tại điểm chạy lại có một bản ghi được nhận theo `formats.md` mục 7.6 thì superblock này không phải bản mới nhất: shard bỏ đường ấm và đi đường khôi phục sau crash (mục 13.2).
3. Ghi superblock với `clean = 0` và `epoch` mới (mục 13.1), rồi fsync **trước khi** chuyển sang `Ready` (INV-20). Nhờ vậy một lần crash sau đó không bị nhận nhầm là tắt êm.

### 13.5 Dựng lại bảng segment

Khi mở kho, trạng thái của từng segment SSD được dựng theo thứ tự ưu tiên sau, cái trước thắng cái sau:

1. Các segment của chuỗi CKPT đang nạp: `Sealed`, dòng CKPT.
2. Chuỗi D0 tìm được khi chạy lại, từ segment chạy lại trở đi: các segment đã đi qua là `Sealed`; segment chứa đuôi là `Open` (ảnh của nó được giữ từ lần đọc khi chạy lại); `next_seg` của segment chứa đuôi là `Reserved` cho D0. Mục của các segment này trong bảng của checkpoint bị bỏ qua.
3. Từ bảng segment của checkpoint: segment D0 nằm trước segment chạy lại, segment D1, D2, và segment `PendingFree`. Segment D1, D2 đang `Open` trong bảng thành `Sealed` (các khối sau `fill` có thể đã bị lần chạy trước ghi).
4. Mọi mục dòng C trong bảng: về `Free` khi khôi phục sau crash; giữ nguyên khi khởi động ấm, riêng segment đang `Open` thành `Sealed`.
5. Mọi segment còn lại: `Free`, kèm `Trim` (gộp dải liền nhau).

Chi tiết:

- Dòng 2, khi segment chứa đuôi chưa có phần đầu hợp lệ: nó là `Reserved` cho D0, không có ảnh và chưa có segment đặt trước (mục 13.2 bước 5).
- Dòng 3, "nằm trước segment chạy lại": segment D0 trong bảng có `seg_seq` nhỏ hơn `seg_seq` của segment chạy lại. `seg_seq` của segment chạy lại lấy từ phần đầu của nó trên đĩa khi phần đầu đó qua được các kiểm ở `formats.md` mục 7.6, không thì lấy từ mục của nó trong bảng khi mục đó khác `Reserved`. Không có cả hai nghĩa là segment chạy lại chưa từng được mở: mọi segment D0 đã mở trong bảng đều nằm trước nó. Mục D0 khác trong bảng mà chuỗi không đi tới thì rơi vào dòng 5.
- Segment về `Free` ở dòng 4 cũng được `Trim`, gộp chung với dòng 5.
- Giá trị nạp từ bảng: `flushed = durable = fill`. Segment D0 nằm trước segment chạy lại và mọi segment D1, D2 có `last_lsn = ckpt_lsn` và `first_lsn = 0`.
- Segment D0 từ segment chạy lại trở đi lấy `first_lsn`, `last_lsn`, `fill` từ lần duyệt khi chạy lại: chuỗi tìm thấy khi chạy lại thắng bảng segment. `rec_total` của chúng là số bản ghi hợp lệ từ offset 64 tới `fill` (với segment chạy lại, phần nằm trước điểm chạy lại cũng được đếm, nhưng không được áp dụng lại). `rec_live` chỉ là ước lượng (mục 7.1): segment chạy lại lấy giá trị trong bảng của checkpoint làm gốc rồi cập nhật khi chạy lại; các segment sau nó được tính lại khi chạy lại.
- Mọi segment được dựng lại lúc mở kho có `bad = false`, `reserve_at_alloc = 0`, `free_at_alloc = NONE_U32`. Nhờ vậy phép kiểm INV-16 (`free_at_alloc > reserve_at_alloc`) không báo oan sau khi mở lại.
- Khởi động ấm đi qua cùng danh sách. Chuỗi D0 ở dòng 2 khi đó chỉ gồm segment chứa đuôi và segment đặt trước của nó.

## 14. Bộ dọn nhóm bền

Hiện thực: chặng 7.

### 14.1 Khi nào chạy

Bộ dọn bắt đầu dọn một segment khi không có checkpoint đang chạy, và một trong hai điều kiện sau đúng:

1. **Thiếu chỗ.** Số segment rỗi cộng số segment `PendingFree` không lớn hơn `LOW_WATER`.
2. **Nhường chỗ cho cache.** Số segment rỗi không lớn hơn `LOW_WATER + LOW_WATER_SLACK`, đang có segment cache đã đóng trên SSD, và rác của nhóm bền vượt `DURABLE_GARBAGE_PCT` phần trăm.

- Segment `PendingFree` được tính ở điều kiện 1 vì checkpoint kế tiếp sẽ trả chúng. Không tính thì số rỗi không tăng trong lúc dọn, và bộ dọn chép mãi cho tới khi dùng hết phần đệm, rồi PUT bền nhận `ERR_FULL`.
- Điều kiện 2 cần vì việc đẩy segment cache trả chỗ ngay, nên khi hai nhóm cùng chạy số rỗi luôn được giữ quanh `LOW_WATER` và điều kiện 1 hiếm khi đúng. Không có điều kiện 2 thì rác của nhóm bền lấn dần tới khi hết chỗ của cache trên SSD.
- Rác của nhóm bền là `(T − L) / T`, với `T` và `L` là tổng `rec_total` và tổng `rec_live` của mọi segment D0, D1, D2 ở trạng thái `Sealed` có `bad = false`. `SegTab` giữ sẵn hai tổng này và cập nhật khi segment đổi trạng thái hoặc `rec_live` đổi; không quét bảng segment ở mỗi `tick`.
- Hai điều kiện chỉ được xét lúc chọn segment. Segment đã bắt đầu thì được dọn tới hết. Checkpoint bắt đầu giữa chừng thì bộ dọn nghỉ ở vị trí đang duyệt và làm tiếp khi checkpoint xong hoặc bị huỷ.

Bộ dọn không bắt đầu dọn một segment khi chỗ còn lại ở đích (segment đang mở của dòng đích cộng số segment mà D1, D2 còn được cấp theo mục 7.2) nhỏ hơn lượng sống ước tính của nó.

- Lượng sống ước tính của một segment là `fill × rec_live / rec_total` byte.
- Chỗ còn lại ở đích, tính bằng byte: phần chưa dùng của segment đang mở của dòng đích, cộng `SEG_SIZE` cho mỗi segment mà D1, D2 còn được cấp (số rỗi trừ `RESERVE_CKPT`, khi hiệu đó dương).

### 14.2 Chọn segment

Ứng viên: segment D0, D1, D2 ở trạng thái `Sealed`, có `bad = false`, có `last_lsn <= ckpt_lsn` của checkpoint bền gần nhất. Điều kiện LSN bảo đảm mọi bản ghi xoá trong segment đã hết tác dụng, và mọi bản ghi của nó đã qua bước cài đặt.

Điểm: `(1 - u) * tuổi / u`, với `u = rec_live / rec_total` và tuổi tính bằng `seg_seq` hiện tại trừ `seg_seq` của segment. Nếu `u = 0` (hoặc `rec_total = 0`) thì điểm là vô cùng. Segment có `u = 1` (điểm 0) không bao giờ được chọn. Chọn điểm cao nhất; bằng nhau thì chọn `seg_id` nhỏ hơn.

### 14.3 Dọn một segment

1. Đọc cả segment (một `Read` 1 MiB), trừ khi còn ảnh trong RAM.
2. Duyệt bản ghi theo cách khoan dung ở mục 7.4, mỗi `tick` tối đa `TICK_BUDGET` bản ghi.
3. Bản ghi xoá: bỏ.
4. Bản ghi còn lại: nó còn sống khi có ô trỏ đúng địa chỉ của nó, hoặc có ô trỏ tới một bản sao nóng mà `home` là địa chỉ của nó. Không sống thì bỏ.
5. Bản ghi sống mà khoá của nó đang bị giữ: bỏ qua, và quay lại sau khi khoá nhả (mục 6.3). Bản ghi sống đã hết hạn: gỡ ô của nó, dù ô trỏ thẳng vào nó hay trỏ tới bản sao nóng của nó.
6. Bản ghi sống còn lại: nối bản chép vào dòng nguội hơn (D0 sang D1, D1 sang D2, D2 ở lại D2), giữ nguyên `lsn`, `expire_at`, `flags`, `epoch`. Sau đó hoặc `replace` ô sang địa chỉ mới, với `span` tính cho vị trí mới, hoặc sửa trường `home` trong ảnh RAM của bản sao nóng.
7. Hết segment, và mọi bản ghi bị bỏ qua vì khoá đã được xử lý: nếu lượt duyệt không gặp vùng không hợp lệ nào thì chuyển segment sang `PendingFree`. Nếu có gặp thì làm tiếp theo mục 7.4 (quét tham chiếu, cứu bản ghi, và chỉ cách ly khi một tham chiếu trỏ tới bản ghi không hợp lệ).

Dòng đích không cấp được segment giữa chừng: bộ dọn dừng ở bản ghi đó và thử lại ở `tick` sau. Segment đang dọn vẫn là `Sealed`.

Một segment bền chỉ rời trạng thái `Sealed` qua thủ tục này. Không bao giờ dựa vào `rec_live` để trả segment (INV-12).

D1 và D2 ghi giống D0 về mặt khối: mỗi lần ghi bắt đầu ở một khối mới và không ghi lại khối đã ghi. Chúng không cần fsync theo từng lần ghi; mục 12.3 bước 1 lo việc fsync trước mỗi checkpoint. Ô được trỏ sang bản chép trước khi bản chép được fsync; điều đó an toàn vì bản ghi nguồn còn nguyên trong segment cũ cho tới khi một checkpoint kế tiếp có hiệu lực (mục 12.4, INV-18).

## 15. Lịch việc nền

Hiện thực: chặng 2 (bước 2 và 6), chặng 3 (bước 1), chặng 5 (bước 3), chặng 6 (bước 4), chặng 7 (bước 5).

Mỗi lần `tick` làm theo thứ tự cố định sau, mỗi mục có ngân sách riêng:

1. Bơm commit: bắt đầu commit nếu đủ điều kiện (mục 10.2).
2. Đẩy khỏi RAM nếu số segment RAM rỗi dưới `RAM_FREE_MIN` (mục 8.1): tối đa `TICK_BUDGET` bản ghi.
3. Xử lý segment cache hết hạn; và đẩy segment cache nếu số segment SSD rỗi không lớn hơn `LOW_WATER`: tối đa `TICK_BUDGET` bản ghi.
4. Một bước checkpoint nếu đang chạy hoặc một điều kiện ở mục 12.1 đúng.
5. Một bước dọn nếu đủ điều kiện ở 14.1: tối đa `TICK_BUDGET` bản ghi.
6. Nếu còn việc nền dang dở: phát `WakeAt` sau `TICK_WAKE_NS`.

- Việc nền bỏ qua bản ghi có khoá đang bị giữ (mục 6.3). Một segment còn bản ghi như vậy tính là việc dang dở ở bước 6.
- Một bước checkpoint chép tối đa `ckpt_pages_per_tick` trang chính (mục 12.3 bước 4).
- Khi shard đang `Booting`, `tick` không làm việc nền nào. Khi `Draining`, áp thêm các giới hạn ở mục 13.3.
- Thứ tự và ngân sách là một phần của hành vi tất định. Đổi chúng cần `D-n`.

## 16. Lớp I/O thật

Hiện thực: chặng 2 (mạng), chặng 4 (file).

- Mỗi shard một luồng, một ring. Cờ mở ring: `SINGLE_ISSUER` và `DEFER_TASKRUN`; kernel không nhận thì mở lại không có hai cờ này và ghi cảnh báo.
- `Driver::new` và `Driver::run` phải được gọi trên cùng một luồng (ràng buộc của cờ `SINGLE_ISSUER`).
- Mạng: mỗi shard nghe ở cổng `port_base + shard_id`, bằng một socket có `SO_REUSEADDR` (`std::net::TcpListener::bind` đặt sẵn cờ này). Thiếu cờ đó thì sau khi server bị giết lúc còn kết nối, cổng bị từ chối cả phút. Nhận kết nối, đọc vào bộ đệm của kết nối, cắt khung bằng `emberkv-proto`, tạo `Event::Request`.
- `HELLO` do lớp này trả lời từ `Hello` mà `emberkv-server` truyền vào; lõi không tham gia.
- Mỗi kết nối tối đa `CONN_PENDING_MAX` request chưa trả lời. Request "chưa trả lời" của một kết nối là request đã đưa vào máy mà byte cuối của response chưa được ghi vào socket. Khung mà driver tự trả lời (`HELLO`, khung bị từ chối ở lớp khung) cũng tính là chưa trả lời cho tới khi byte cuối của response được ghi (D-23). Vượt thì ngừng đọc kết nối đó cho tới khi vơi.
- Đồng hồ: lớp này đưa đồng hồ thô vào `Time` (`CLOCK_MONOTONIC` cho `mono_ns`, `CLOCK_REALTIME` cho `wall_s`). Việc kẹp theo `wall_floor` do lõi làm (mục 4.1).
- File: mở bằng `O_RDWR | O_DIRECT`. Hệ file không hỗ trợ `O_DIRECT` trả `EINVAL` lúc mở: khi đó mở lại không có cờ này nếu có `--allow-buffered`, ngược lại báo lỗi.
- `Read` cấp một `AlignedBuf` đúng độ dài, trả nó trong `ReadDone`. Đọc thiếu byte là lỗi `IoError::ShortRead`; lỗi của hệ điều hành là `IoError::Os`.
- `Write` chỉ thành công khi kernel báo đã ghi đúng bằng độ dài yêu cầu. Ghi thiếu byte, kể cả 0 byte, được trả về thành `WriteDone` mang `IoError::Os` với mã `EIO`, và lõi phát `Fatal` (D-15). Coi một kết quả dương nhỏ hơn độ dài là thành công thì lệnh bền được xác nhận trong khi một phần bản ghi chưa xuống đĩa.
- Lời gọi chờ của ring trả về lỗi `EINTR` khi một tín hiệu tới giữa lúc chờ. Đó không phải lỗi: vòng lặp xét cờ dừng rồi chạy tiếp như khi không có sự kiện nào.
- Tuổi thọ của bộ đệm: mọi bộ đệm đã trao cho kernel (đọc, ghi file; nhận, gửi trên socket) phải sống và không bị dời chỗ cho tới khi lệnh của nó hoàn tất. Điều này đúng cả khi `run` trả về sớm vì lỗi và khi `Driver` bị huỷ: `Driver` huỷ các lệnh còn đang chạy rồi chờ chúng hoàn tất, hoặc cố ý không giải phóng các bộ đệm đó. Giải phóng sớm thì kernel ghi vào vùng nhớ đã thuộc về thứ khác.
- `Sync` dùng `fdatasync`.
- `Trim` dùng `fallocate` với `ZERO_RANGE | KEEP_SIZE`: vùng đọc ra byte 0 mà file vẫn giữ chỗ đã cấp. Không dùng `PUNCH_HOLE`: nó trả chỗ về cho hệ file, và một lần ghi sau đó có thể gặp hết chỗ của hệ file, tức là `Fatal`. Lỗi của `Trim` bị bỏ qua. Lõi không được dựa vào việc một vùng đã `Trim` đọc ra byte 0.
- Thứ tự giữa `Trim` và `Write`: `Trim` chạy bất đồng bộ và không có sự kiện về máy, trong khi lõi được cấp lại segment và ghi vào nó ngay sau khi phát `Trim`. io_uring không giữ thứ tự giữa hai lệnh đã nộp, nên một `fallocate` chạy muộn sẽ xoá dữ liệu vừa ghi. Vì vậy lớp điều khiển giữ danh sách các `Trim` chưa hoàn tất, và chỉ nộp một `Write` có vùng chạm một `Trim` như vậy sau khi `Trim` đó hoàn tất, dù thành công hay lỗi. Một `Trim` dài hơn 64 MiB được chia thành nhiều lệnh `fallocate`, mỗi lệnh tối đa 64 MiB, để một `Write` chỉ phải chờ đúng khúc nó chạm: lúc mở lại sau crash, một `Trim` gộp có thể phủ gần hết ổ. Bộ mô phỏng không thấy được lỗi này, vì ở đó `Trim` có hiệu lực ngay.
- `Action::Fatal`: `Driver::run` trả `Err` kèm lý do; `emberkv-server` in ra stderr và thoát với mã khác 0.
- `user_data` của mỗi lệnh gói loại lệnh và mã kết nối, hoặc, với lệnh file, số thứ tự do `Driver` cấp riêng cho lệnh đó; `Driver` tra bảng từ số này ra `IoId`. `IoId` dùng đủ 64 bit nên không gói được cùng loại lệnh.
- Lớp này không chứa logic của kho. Nó chỉ dịch hành động thành lệnh io_uring và kết quả thành sự kiện. Ngoại lệ duy nhất là `HELLO`.
- Mọi lời gọi `libc` nằm trong module `emberkv_uring::sys` (mục 3).

## 17. Server, client, cấu hình

Hiện thực: chặng 2 (thuần RAM, một shard), chặng 3 (`format` trong lõi), chặng 4 (`format` và `run` trên file), chặng 8 (nhiều shard).

```
emberkv-server format --dir <thư mục> --shards <n> --shard-gb <g> --max-keys <k mỗi shard> [--force]
emberkv-server run    --dir <thư mục> --port <cổng gốc> --ram-gb <tổng RAM cho ảnh bản ghi> [--pin] [--allow-buffered]
emberkv-server run    --ram-only --port <cổng gốc> --ram-gb <g> --max-keys <k> [--hash-seed <s>]
emberkv-bench  <lệnh con> --host <máy, mặc định 127.0.0.1> --port <cổng gốc> …
```

Tạo kho:

- `emberkv-server format` tạo file từng shard và cấp chỗ. File luôn được tạo mới hoàn toàn (có `--force` thì xoá file cũ, tạo lại, `fallocate`), nên vùng segment của một kho vừa tạo toàn byte 0. Thư mục đã có kho mà không có `--force` thì `format` từ chối.
- Nội dung do hàm `format` của lõi ghi (module `superblock`): chỉ hai superblock rồi `Sync`; không ghi gì vào vùng segment. Bản A có `sb_seq = 1`, bản B có `sb_seq = 2`; hai bản giống nhau ở mọi trường khác: `epoch = 0`, `clean = 0`, `ckpt_first_seg = NONE_U32`, `d0_first_seg = 0`, `ckpt_lsn = 0`.
- Trước khi báo xong, `emberkv-server format` gọi `sync_all` cho từng file rồi cho thư mục chứa chúng. Thiếu bước thứ hai thì tên file có thể mất sau một lần mất điện, kéo theo cả kho.
- `format` từ chối `ssd_segs` lớn hơn `MAX_SSD_SEGS`. `nbuckets = ceil(max_keys / 7)` (`formats.md` mục 5).
- Phần đầu của segment D0 đầu tiên không được ghi lúc tạo kho. Nó xuống đĩa cùng lần commit đầu tiên (mục 10.1).

Chạy:

- `emberkv-server run` trên file: đọc superblock của từng file bằng `std::fs` lúc khởi động để kiểm kho (đúng `store_id`, `nshards`, `shard_id`, `seg_size`, `block`) và để dựng `Hello` cho từng shard, rồi mới sinh luồng shard.
- `run` khoá độc quyền file của từng shard bằng `std::fs::File::try_lock` trước khi đọc superblock, và giữ khoá tới khi thoát. `format --force` cũng phải lấy được khoá của file cũ trước khi xoá nó. Chưa lấy được khoá thì thử lại, tối đa 5 giây, rồi mới báo kho đang được dùng và thoát với mã khác 0. Phải thử lại vì sau `kill -9`, kernel có thể còn giữ file thêm một lúc cho các lệnh io_uring đang bay của tiến trình cũ. Cổng nghe còn bận cũng được thử lại trong cùng khoảng đó. Hai tiến trình cùng ghi một file sẽ làm hỏng kho.
- `--ram-only` chạy không có file: chỉ nhóm cache, không có SSD. Nó luôn chạy đúng một shard (`nshards = 1`); `--hash-seed` mặc định 0; `nbuckets` tính từ `--max-keys`.
- `ShardConfig`: mục 4.1. `--ram-gb` được đổi ra số segment 1 MiB rồi chia đều cho các shard thành `ram_segs`. Mỗi shard phải nhận ít nhất `RAM_SEGS_MIN_SSD` segment (`RAM_SEGS_MIN` khi `--ram-only`); không đủ thì `run` báo lỗi.
- `HELLO` do lớp điều khiển (`emberkv-uring`) trả lời từ `Hello` mà `emberkv-server` truyền vào; lõi không tham gia.
- `Action::Fatal` ở lớp điều khiển thật: `Driver::run` trả `Err` kèm lý do; `emberkv-server` in ra stderr và thoát với mã khác 0.
- `SIGINT` và `SIGTERM` bật cờ dừng; lớp điều khiển đưa `Event::Shutdown` vào máy và chạy tới khi nhận `Action::Stopped`.

Hai cờ chỉ để đo của `emberkv-server run` (chặng 5), chỉ dùng trên kho tạo riêng cho phép đo:

- `--wall-scale <k>`: `wall_s` đưa vào lõi tiến nhanh gấp `k` lần kể từ lúc khởi động.
- `--no-ttl-classes`: mọi bản ghi cache được nhận vào C7. Chặng 5 thêm trường `no_ttl_classes: bool` vào `ShardConfig` cho cờ này; mặc định `false`.

Máy phát tải: `emberkv-bench trace --file <đường dẫn> [--speed <k>]` phát lại một trace, nhanh gấp `k` lần theo cột thời điểm. H2 và H3 đo với cùng `k` ở server và ở máy phát, và ghi `k` vào báo cáo.

Client: thư viện đồng bộ. `Client::connect(host, port_base)` gọi `HELLO` tới cổng gốc để lấy `nshards` và `hash_seed`, rồi mở một kết nối tới mỗi shard. Mỗi lệnh tính băm và gửi tới đúng shard. Client hỗ trợ gửi dồn nhiều request trước khi đọc trả lời.

## 18. Lỗi

Lỗi của request:

| Tình huống | Xử lý |
|---|---|
| Request sai định dạng, sai độ dài | `ERR_BAD_REQUEST`, giữ kết nối |
| Key hoặc value quá giới hạn | `ERR_TOO_LARGE` |
| Key không thuộc shard | `ERR_WRONG_SHARD` |
| Hết chỗ RAM hoặc SSD cho lệnh ghi | `ERR_FULL` |
| Request tới khi shard đang `Booting` | `ERR_NOT_READY` |
| Request tới khi shard đã `Draining` | `ERR_SHUTTING_DOWN` |

Lỗi đọc. Quy tắc chung: mọi lần đọc SSD mà kết quả hỏng (bản ghi, phần đầu segment, superblock hoặc mục checkpoint không hợp lệ) hoặc `ReadDone` mang lỗi được **đọc lại đúng một lần** (`read_retries` tăng). Chỉ khi lần thứ hai vẫn hỏng mới áp bảng dưới.

| Tình huống sau khi đã đọc lại | Xử lý |
|---|---|
| GET nhóm bền | Ô giữ nguyên; xét tiếp các ứng viên còn lại. Có ứng viên khớp key thì trả nó; không ứng viên nào khớp thì trả `ERR_CORRUPT` (mục 9.1) |
| GET nhóm cache | Gỡ ô; coi như không có |
| Ứng viên nhóm bền nằm trong một ảnh dựng từ SSD lúc mở kho (mục 13.2 bước 5) mà bản ghi không hợp lệ | Như một ứng viên nguội vẫn hỏng sau khi đã đọc lại: GET theo dòng đầu của bảng này, đọc xác minh theo dòng dưới. Không phát thêm `Read` |
| Đọc xác minh cho PUT, DELETE bền, hoặc khi chạy lại D0 | Coi ứng viên đó là bản cũ của key (nó sẽ bị thay hoặc gỡ, mục 9.3). Lệnh vẫn trả `OK` |
| Bộ dọn đọc một segment bền | Duyệt khoan dung, cứu bản ghi theo tham chiếu, rồi mới cách ly (mục 7.4) |
| Hết hạn hoặc đẩy một segment cache | Quét toàn bộ chỉ mục bằng `remove_where` (mục 7.4) |
| Superblock | Dùng bản còn lại; cả hai hỏng thì `Fatal` |
| Checkpoint | `Fatal` |
| Segment D0 khi chạy lại | `ReadDone` mang lỗi: `Fatal`. Dữ liệu không hợp lệ: theo luật ở `formats.md` mục 7.6 (mục 13.2); có dấu hiệu thiếu dữ liệu bền thì `Fatal` (D-25) |
| `Write` hoặc `Sync` lỗi | `Fatal` (không đọc lại, không thử lại) |

- Bộ đếm: `ReadDone` vẫn mang lỗi sau khi đã đọc lại thì tăng `err_read`; bản ghi vẫn không hợp lệ sau khi đã đọc lại thì tăng `err_corrupt`, trừ segment D0 đọc lúc mở kho (mục 13.2). Hai bộ đếm không tăng cùng lúc cho một sự cố.
- Trong mô phỏng, lỗi đọc được tiêm là thoáng qua (`sim.md` mục 4), nên lần đọc lại luôn thành công và `ERR_CORRUPT` không bao giờ là trả lời hợp lệ ở đó. Nhánh "vẫn hỏng sau khi đọc lại" được phủ bằng test với đĩa giả dựng tay.

## 19. Bộ đếm

`Stats` là struct có các trường `pub u64` sau. Lệnh `STATS` trả mỗi trường một dòng `tên=giá trị`, theo đúng thứ tự bảng. Thêm bộ đếm mới không cần `D-n`; đổi tên thì cần.

| Tên | Ý nghĩa | Từ chặng |
|---|---|---|
| `get_cache`, `get_durable` | Số lệnh GET theo nhóm | 2, 3 |
| `put_cache`, `put_durable` | Số lệnh PUT được nhận | 2, 3 |
| `delete_cache`, `delete_durable` | Số lệnh DELETE được nhận | 2, 3 |
| `hit_ram_cache`, `hit_ram_durable` | GET trả value từ RAM | 2, 3 |
| `hit_ssd_cache`, `hit_ssd_durable` | GET trả value sau khi đọc SSD | 5, 4 |
| `miss_cache`, `miss_durable` | GET trả `NOT_FOUND` | 2, 3 |
| `client_bytes_cache`, `client_bytes_durable` | Tổng byte key cộng value của các PUT được nhận | 2, 3 |
| `ssd_bytes_d0`, `ssd_bytes_d1`, `ssd_bytes_d2` | Byte đã nộp lệnh ghi xuống từng dòng bền, kể cả phần đệm | 3, 7, 7 |
| `ssd_bytes_c` | Byte đã nộp lệnh ghi xuống các dòng C | 5 |
| `ssd_bytes_ckpt` | Byte đã nộp lệnh ghi cho checkpoint và superblock | 3 |
| `segs_opened`, `segs_freed` | Số segment SSD đã mở, đã trả | 3 |
| `segs_free`, `ram_segs_used` | Giá trị hiện thời: segment SSD rỗi, segment RAM đang dùng | 3, 2 |
| `full_ssd` | Lệnh bền nhận `ERR_FULL` vì thiếu segment SSD (mục 7.2) | 3 |
| `segs_pending` | Giá trị hiện thời: segment `PendingFree` | 7 |
| `ram_drop_cold`, `ram_drop_expired`, `ram_drop_short_ttl`, `ram_drop_no_space` | Bản ghi cache rời RAM mà không xuống SSD, theo lý do | 2, 2, 5, 5 |
| `ram_to_hot`, `ram_to_ssd` | Bản ghi được chép sang vùng nóng; được nhận xuống dòng C | 2, 5 |
| `cseg_freed_expired`, `cseg_freed_evicted` | Segment cache được trả vì hết hạn; vì bị đẩy | 5 |
| `cseg_reinsert_bytes` | Byte được chép lại khi đẩy segment cache | 5 |
| `clean_segs`, `clean_read_bytes`, `clean_copy_bytes`, `clean_quarantined` | Bộ dọn: segment đã dọn, byte đọc, byte chép, segment bị cách ly | 7 |
| `commits`, `commit_records`, `commit_pad_bytes` | Commit D0: số lần, số bản ghi, byte đệm | 3 |
| `ssd_reads_get`, `ssd_reads_verify`, `ssd_reads_bg` | Lần đọc SSD cho GET, cho đọc xác minh, cho việc nền | 4 |
| `read_retries` | Lần đọc lại sau một lần đọc hỏng | 4 |
| `err_corrupt`, `err_read` | Bản ghi hỏng sau khi đã đọc lại; `ReadDone` lỗi sau khi đã đọc lại | 4 |
| `index_used_slots`, `index_overflow_buckets`, `index_bytes` | Chỉ mục: ô đang dùng, bucket tràn đang dùng, tổng byte của bảng chính và vùng tràn | 2 |
| `ckpt_count`, `ckpt_aborted` | Checkpoint hoàn tất; bị huỷ | 6 |
| `recover_replayed`, `recover_verify_reads` | Lần khôi phục gần nhất: bản ghi D0 đã chạy lại, lần đọc xác minh | 3, 4 |

Công thức của các giả thuyết: H1 = `index_bytes / index_used_slots`; H2 = `ssd_bytes_c / client_bytes_cache`; H3 = `cseg_freed_expired / (cseg_freed_expired + cseg_freed_evicted)`; H4 = `(ssd_bytes_d0 + ssd_bytes_d1 + ssd_bytes_d2 + ssd_bytes_ckpt) / client_bytes_durable`, tính trên hiệu số bộ đếm của giai đoạn đo.
