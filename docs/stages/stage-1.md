# Chặng 1: Nền tất định

Trạng thái spec: ĐÃ DUYỆT

## Mục tiêu

Có các viên gạch dùng chung (bộ đệm căn lề, băm, checksum, kiểu cơ sở, giao diện của lõi) và một bộ mô phỏng hoàn chỉnh. Bộ mô phỏng phải chứng minh được giá trị của mình trước khi có kho thật: nó chạy một kho đồ chơi, và bắt được năm lỗi cấy vào kho đó.

## Phạm vi

- Làm: `emberkv-buf`; `emberkv-hash` (băm, checksum, `Class`, `KeyHash`, giới hạn key và value); các module `consts`, `types`, `api` của `emberkv-core`; toàn bộ khung `emberkv-sim`; bản đầy đủ của `scripts/sim.sh`.
- Không làm: chỉ mục, segment, bất kỳ logic lưu trữ nào trong `emberkv-core`.

## Việc

Mười việc, làm theo số thứ tự. Hai quy ước chung cho các khối "Hợp đồng" của chặng này:

- Các kiểu giá trị nhỏ (kiểu bọc một số, enum không mang dữ liệu, `Time`, `Stream`) có `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`. `IoId`, `SegId`, `Addr` có thêm `PartialOrd`, `Ord`. `Op`, `Response`, `IoError`, `Violation` có `Debug`, `Clone`, `PartialEq`.
- Unit test nằm trong chính file nguồn của việc. Test tích hợp nằm ở file dưới `tests/` mà việc liệt kê trong "Chạm file".

### T-1.1 Bộ đệm căn 4096 byte

- **Mục tiêu:** Một kiểu bộ đệm dùng được cho `O_DIRECT`, gói kín mọi `unsafe`.
- **Đọc trước:** `architecture.md` mục 3, 4.1; `formats.md` mục 1.
- **Chạm file:** `crates/emberkv-buf/src/lib.rs`.
- **Hợp đồng:**

```rust
pub const ALIGN: usize = 4096;
pub struct AlignedBuf { /* riêng tư */ }
impl AlignedBuf {
    /// len phải lớn hơn 0 và là bội của ALIGN, ngược lại trả None.
    pub fn zeroed(len: usize) -> Option<AlignedBuf>;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;        // luôn false; đi kèm len
    pub fn as_slice(&self) -> &[u8];
    pub fn as_mut_slice(&mut self) -> &mut [u8];
    pub fn as_ptr(&self) -> *const u8;
    pub fn as_mut_ptr(&mut self) -> *mut u8;
}
impl Clone for AlignedBuf;                 // chép nội dung sang vùng nhớ mới
impl std::fmt::Debug for AlignedBuf;       // in độ dài và 16 byte đầu
```

  `ALIGN` chỉ được khai báo ở đây. Lõi định nghĩa `BLOCK` từ nó (T-1.3). Cấp phát bằng `std::alloc::alloc_zeroed` với `Layout` căn `ALIGN`. Giải phóng trong `Drop`. Mỗi khối `unsafe` có chú thích `// SAFETY:` nêu lý do.
- **Nghiệm thu:**
  1. Con trỏ trả về chia hết cho 4096, với các độ dài 4096, 8192, 1 048 576.
  2. Nội dung ban đầu toàn byte 0.
  3. `zeroed(0)` và `zeroed(100)` trả `None`.
  4. `clone` cho nội dung bằng nhau ở địa chỉ khác nhau.
  5. Ghi rồi đọc lại toàn bộ bộ đệm 1 MiB cho đúng dữ liệu.
  6. Chuỗi `Debug` của một bộ đệm 1 MiB có độ dài và 16 byte đầu, và ngắn hơn 200 ký tự.
- **Bất biến liên quan:** không có.
- **Review:** bắt buộc (có `unsafe`).
- **Phụ thuộc:** chặng 0.

### T-1.2 Băm, checksum, `Class`, `KeyHash`, giới hạn key và value

- **Mục tiêu:** XXH64 và CRC32C tự viết, đối chiếu với thư viện chuẩn trong test; cùng các kiểu và hằng mà lõi, giao thức và client đều cần.
- **Đọc trước:** `formats.md` mục 1, 2; `architecture.md` mục 2, 3.
- **Chạm file:** `crates/emberkv-hash/src/lib.rs`, `crates/emberkv-hash/Cargo.toml`.
- **Hợp đồng:**

```rust
pub const KEY_MIN: usize = 1;
pub const KEY_MAX: usize = 255;
pub const VAL_MAX: usize = 8192;

pub fn xxh64(seed: u64, data: &[u8]) -> u64;
/// Băm của [class_byte] ++ key mà không phải cấp phát.
pub fn key_hash(seed: u64, class_byte: u8, key: &[u8]) -> u64;
pub fn crc32c(data: &[u8]) -> u32;
pub struct Crc32c { /* riêng tư */ }
impl Crc32c { pub fn new() -> Self; pub fn update(&mut self, data: &[u8]); pub fn finish(&self) -> u32; }
impl Default for Crc32c;

pub enum Class { Cache = 0, Durable = 1 }
impl Class {
    pub fn code(self) -> u8;                       // 0 hoặc 1: class_byte của băm, bit nhóm của ô và của bản ghi, trường class của giao thức
    pub fn from_code(code: u8) -> Option<Class>;   // None với mã khác 0 và 1
}

pub struct KeyHash(pub u64);
impl KeyHash {
    pub fn shard(self, nshards: u16) -> u16;
    pub fn bucket(self, nbuckets: u32) -> u32;
    pub fn tag(self) -> u16;
    pub fn hm(self) -> u32;
    pub fn hs(self) -> u16;
}
```

  - CRC32C dùng đa thức Castagnoli, hiện thực bằng bảng tra dạng slicing-by-8 (tám bảng 256 mục, mỗi vòng xử lý 8 byte), không dùng `unsafe`. Bộ mô phỏng tính CRC rất nhiều; bản tra từng byte chậm hơn khoảng ba lần. Cách chia bit của `KeyHash` theo `formats.md` mục 2.
  - Mọi tên trên xuất ở gốc crate.
  - `KEY_MIN`, `KEY_MAX`, `VAL_MAX` chỉ được khai báo ở đây. `emberkv-core` xuất lại ở `consts`; `emberkv-proto` và `emberkv-client` lấy thẳng từ crate này. `Class` và `KeyHash` cũng vậy, lõi xuất lại ở `types`.
  - Hai thư viện đối chiếu chỉ nằm trong `[dev-dependencies]` của `emberkv-hash`: `xxhash-rust = { version = "0.8", features = ["xxh64"] }` và `crc32c = "0.6"`.
- **Nghiệm thu:**
  1. `crc32c(b"123456789") == 0xE3069283`.
  2. Với 10 000 đầu vào sinh từ một bộ sinh số cố định, độ dài 0 đến 4096: `xxh64` bằng kết quả của `xxhash-rust`, và `crc32c` bằng kết quả của crate `crc32c`.
  3. `key_hash(seed, c, key) == xxh64(seed, [c] ++ key)` với mọi độ dài key từ 1 đến 255.
  4. `Crc32c` chia đầu vào thành các khúc tuỳ ý vẫn cho cùng kết quả với `crc32c`.
  5. Giá trị cố định của XXH64, để băm không phụ thuộc vào thư viện đối chiếu: `xxh64(0, b"") == 0xEF46DB3751D8E999`; `xxh64(0, b"abc") == 0x44BC2CF5AD770999`; `xxh64(1, &[0, 1, …, 99]) == 0x3D19A3A2098A7023` (đầu vào là 100 byte có giá trị 0 đến 99).
  6. `key_hash(0x1234, 0, b"k1") == 0x40638800237B57CA` và `key_hash(0x1234, 1, b"k1") == 0x60CD9CF8282E3A30`.
  7. `KeyHash::shard` luôn nhỏ hơn `nshards`, `bucket` luôn nhỏ hơn `nbuckets`, thử với `nshards` từ 1 đến 64 và `nbuckets` không phải luỹ thừa của 2.
  8. Với `KeyHash(0x40638800237B57CA)`: `hs() == 0x4063`, `hm() == 0x8800237B`, `tag() == 0x57CA`, `shard(8) == 2`, `shard(1) == 0`, `bucket(1000) == 531`.
  9. `Class::from_code` của 0 và 1 cho lại đúng `code`; `from_code(2)` trả `None`.
- **Bất biến liên quan:** không có.
- **Review:** không cần.
- **Phụ thuộc:** chặng 0.

### T-1.3 Hằng số và kiểu cơ sở

- **Mục tiêu:** Một chỗ duy nhất trong lõi cho hằng số và cho việc gói, mở địa chỉ và ô chỉ mục.
- **Đọc trước:** `formats.md` mục 1 đến 4, 7.2, 7.3.
- **Chạm file:** `crates/emberkv-core/src/consts.rs`, `crates/emberkv-core/src/types.rs`.
- **Hợp đồng:**
  - `consts.rs` khai báo mọi hằng số trong bảng ở `formats.md` mục 1, trừ bốn cái nằm ở crate đáy: `ALIGN` (ở `emberkv-buf`), và `KEY_MIN`, `KEY_MAX`, `VAL_MAX` (ở `emberkv-hash`). `BLOCK` được định nghĩa từ `ALIGN`. Ba giới hạn được xuất lại. Kiểu của các hằng còn lại do việc này chọn theo nơi dùng: độ dài và offset trong segment là `u32`, offset trong file là `u64`.

```rust
// consts.rs
pub const BLOCK: u32 = emberkv_buf::ALIGN as u32;
pub use emberkv_hash::{KEY_MAX, KEY_MIN, VAL_MAX};
```

  - `types.rs` xuất lại `Class` và `KeyHash`, và khai báo các kiểu sau:

```rust
// types.rs
pub use emberkv_hash::{Class, KeyHash};

pub struct SegId(pub u32);
impl SegId { pub fn is_ram_only(self) -> bool; }

pub struct Addr(u64);                      // 40 bit; 0 = không có
impl Addr {
    pub const NONE: Addr;
    pub fn new(seg: SegId, offset: u32) -> Option<Addr>;   // offset bội của 8, từ 64 đến SEG_SIZE - 8
    pub fn seg(self) -> SegId;
    pub fn offset(self) -> u32;
    pub fn is_none(self) -> bool;
    pub fn raw(self) -> u64;
    pub fn from_raw(raw: u64) -> Option<Addr>;
}

pub struct Slot(u64);                      // 0 = rỗng
impl Slot {
    pub const EMPTY: Slot;
    pub fn new(addr: Addr, tag: u16, class: Class, freq: u8, span: u8) -> Slot;   // freq và span trong 0..=3
    pub fn addr(self) -> Addr; pub fn tag(self) -> u16; pub fn class(self) -> Class;
    pub fn freq(self) -> u8;   pub fn span(self) -> u8; pub fn is_empty(self) -> bool;
    pub fn with_addr(self, addr: Addr, span: u8) -> Slot;
    pub fn with_freq(self, freq: u8) -> Slot;
}

pub enum Stream { D0, D1, D2, C(u8), Ckpt, RamNew, RamHot }   // mã theo formats.md mục 7.2
impl Stream {
    pub fn code(self) -> u8;
    pub fn from_code(code: u8) -> Option<Stream>;
}
pub fn ttl_class(remaining_s: Option<u32>) -> Option<u8>;      // None nếu dưới MIN_SSD_TTL
pub fn span_of(offset: u32, total_len: u32) -> u8;
pub type Lsn = u64;
pub struct Time { pub mono_ns: u64, pub wall_s: u32 }
```

  - `Stream::C(n)` chỉ hợp lệ với `n` từ 0 đến 7. `Slot::new` nhận `freq` và `span` trong 0..=3. Giá trị lớn hơn ở cả hai chỗ là lỗi lập trình (`debug_assert!`).
  - `ttl_class` nhận hạn còn lại tính bằng giây; đối số `None` nghĩa là không có hạn.
- **Nghiệm thu:**
  1. Gói rồi mở `Addr` cho lại đúng (segment, offset) ở các biên: segment 0, `RAM_SEG_BASE - 1`, `RAM_SEG_BASE`, lớn nhất; offset 64 và `SEG_SIZE - 8`.
  2. `Addr::new` trả `None` với offset lẻ, offset nhỏ hơn 64, offset từ `SEG_SIZE` trở lên.
  3. Gói rồi mở `Slot` cho lại đúng năm trường ở mọi giá trị biên; ba bit dự trữ luôn bằng 0.
  4. `ttl_class`: 599 cho `None`; 600 cho 0; 1799 cho 0; 1800 cho 1; 1 382 400 cho 6; không hạn cho 7.
  5. `span_of(4088, 8488) == 3`; `span_of(64, 40) == 0`; `span_of(4088, 16) == 1`; `span_of(4088, 8) == 0`.
  6. `Stream::code` và `Stream::from_code` khớp `formats.md` mục 7.2 cho mọi dòng ghi; `from_code` trả `None` với mã lạ (3, 7, 17, 31, 34, 255).
  7. Mọi hằng số của bảng ở `formats.md` mục 1 dùng được qua `consts` với đúng giá trị (một test liệt kê từng cái). `BLOCK == emberkv_buf::ALIGN as u32`.
- **Bất biến liên quan:** INV-14.
- **Review:** không cần.
- **Phụ thuộc:** T-1.1, T-1.2.

### T-1.4 Kiểu giao tiếp của lõi

- **Mục tiêu:** Chốt các kiểu mà lớp điều khiển và lõi trao đổi, trước khi viết bên nào.
- **Đọc trước:** `architecture.md` mục 4; `protocol.md` mục 3.
- **Chạm file:** `crates/emberkv-core/src/api.rs`.
- **Hợp đồng:** `Op`, `Event`, `Action`, `IoBuf` đúng như khối code ở `architecture.md` mục 4.1. `Time` và `Class` trong khối đó là kiểu của T-1.3 và T-1.2: `api.rs` dùng lại, không khai báo lần hai. `Shard` thuộc chặng 2. Các kiểu còn lại:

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

/// Thứ mà lớp điều khiển chạy. Shard thật và kho đồ chơi đều hiện thực trait này.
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

  - `Response` ứng với bảng trạng thái ở `protocol.md` mục 3, riêng `OK` tách thành `Ok`, `Value(Vec<u8>)`, `Stats(String)`.
  - `DiskView`: `read_at` trả phần đã bền phủ bởi các lần ghi đã hoàn tất; `is_stable` cho biết cả vùng đã được fsync. `check_invariants` dùng `is_stable` cho INV-17 và INV-18.
  - Chuỗi lỗi của `check_invariants` bắt đầu bằng ID bất biến, ví dụ `INV-7: …`.
  - `check_quick` có bản mặc định gọi `check_invariants`. Chỉ `Shard` viết bản riêng (T-2.6).
  - `phase` trả giai đoạn hiện tại trong vòng đời ở `architecture.md` mục 4.2. Bộ mô phỏng dùng nó để biết máy đã `Ready`.
  - `ShardConfig` ở việc này chỉ là khai báo kiểu.
  - `Event` và `Action` hiện thực `Debug`. `Debug` của `Op` và `Response` được viết tay: key và value in độ dài và tối đa 16 byte đầu dạng hex, văn bản của `Stats` chỉ in độ dài, để chuỗi của một `Event` hay `Action` luôn ngắn hơn 300 ký tự. Bản derive in từng byte dưới dạng số: 50 sự kiện cuối của một seed trượt sẽ dài hơn 1 MB và không ai đọc được. Có hàm `Action::digest(&self, h: &mut Crc32c)` đưa mọi trường của hành động, kể cả nội dung bộ đệm, vào một checksum. Bộ mô phỏng dùng nó để kiểm tính tất định.
- **Nghiệm thu:**
  1. Hai hành động giống hệt cho cùng `digest`; khác một byte trong bộ đệm cho `digest` khác.
  2. `IoBuf::Shared` chỉ đưa đúng đoạn `[start, start + len)` vào `digest`.
  3. Mọi kiểu công khai có chú thích tài liệu một dòng.
  4. Một kiểu giả hiện thực `Machine` và một kiểu giả hiện thực `DiskView` dùng được qua `&dyn Machine` và `&dyn DiskView`.
  5. Chuỗi `Debug` của một `Event::Request` mang PUT với key 255 byte và value 8 192 byte ngắn hơn 300 ký tự, và có 8 byte đầu của value. `Action::Reply` mang `Value` 8 192 byte cũng vậy.
- **Bất biến liên quan:** INV-13, INV-14.
- **Review:** không cần.
- **Phụ thuộc:** T-1.1, T-1.3.

### T-1.5 `Rng`, `Clock`, `EventQueue`

- **Mục tiêu:** Ba thành phần cơ sở của bộ mô phỏng.
- **Đọc trước:** `sim.md` mục 1, 2.
- **Chạm file:** `crates/emberkv-sim/src/rng.rs`, `crates/emberkv-sim/src/clock.rs`, `crates/emberkv-sim/src/queue.rs`.
- **Hợp đồng:**

```rust
pub struct Rng { /* riêng tư */ }      // xoshiro256**, khởi tạo bằng splitmix64 từ seed
impl Rng {
    pub fn new(seed: u64) -> Rng;
    pub fn next_u64(&mut self) -> u64;
    pub fn below(&mut self, n: u64) -> u64;                 // đều trên [0, n), n > 0
    pub fn chance(&mut self, num: u32, den: u32) -> bool;   // đúng với xác suất num/den
    pub fn fill(&mut self, buf: &mut [u8]);
    pub fn fork(&mut self) -> Rng;                          // dòng con độc lập
}
pub struct Clock { pub mono_ns: u64, pub wall_s: u32 }
pub struct EventQueue<T> { /* riêng tư */ }   // BTreeMap<(u64 thời điểm, u64 số thứ tự), T>
impl<T> EventQueue<T> {
    pub fn new() -> Self;
    pub fn push(&mut self, at_ns: u64, item: T);
    pub fn pop(&mut self) -> Option<(u64, T)>;
    pub fn clear(&mut self);
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
}
impl<T> Default for EventQueue<T>;
```

  - `Rng::new(seed)`: bốn từ trạng thái là bốn số splitmix64 liên tiếp tính từ `seed`.
  - `Rng::below(0)` là lỗi lập trình (panic).
  - `Rng::fork(&mut self) -> Rng`: lấy `next_u64()` làm seed cho một `Rng` mới.
- **Nghiệm thu:**
  1. Cùng seed cho cùng dãy số; hai seed khác nhau cho dãy khác nhau ngay trong 4 số đầu.
  2. Trạng thái ban đầu của `Rng::new(0)` là bốn số splitmix64 liên tiếp `0xE220A8397B1DCDAF`, `0x6E789E6AA1B965F4`, `0x06C45D188009454F`, `0xF88BB8A8724C81EC`; bốn số đầu ra đầu tiên là `0x99EC5F36CB75F2B4`, `0xBF6E1F784956452A`, `0x1A5F849D4933E6E0`, `0x6AA594F1262D2D2C`. Với `Rng::new(42)` số đầu ra đầu tiên là `0x15780B2E0C2EC716`.
  3. `below(n)` không bao giờ trả giá trị từ `n` trở lên, thử với `n` bằng 1, 2, 3, 1000 và 2^63.
  4. Hai `Rng` cùng seed, mỗi cái `fork` một lần: hai dòng con cho cùng dãy, và dãy đó khác dãy của dòng mẹ.
  5. Hai sự kiện cùng thời điểm ra khỏi hàng theo đúng thứ tự đưa vào.
  6. Sự kiện ra khỏi hàng theo thời điểm không giảm, thử với 10 000 sự kiện ngẫu nhiên.
- **Bất biến liên quan:** INV-13.
- **Review:** không cần.
- **Phụ thuộc:** chặng 0.

### T-1.6 `SimDisk`

- **Mục tiêu:** Đĩa giả đúng mô tả ở `sim.md` mục 3, gồm cả bốn số phận của lần ghi chưa bền khi crash.
- **Đọc trước:** `sim.md` mục 3, 4; `invariants.md` INV-10; `formats.md` mục 1, 8.
- **Chạm file:** `crates/emberkv-sim/src/disk.rs`.
- **Hợp đồng:**

```rust
pub struct WriteToken(u64);       // kiểu mờ
pub struct SyncToken(u64);        // kiểu mờ
pub struct CrashProfile { pub lose_pct: u8, pub torn_pct: u8, pub holes_pct: u8 }   // tổng không quá 100; phần còn lại: áp trọn

pub struct SimDisk { /* riêng tư */ }
impl SimDisk {
    pub fn new(size: u64) -> SimDisk;                                                          // size là bội của BLOCK; đĩa toàn byte 0
    pub fn size(&self) -> u64;
    pub fn check_range(&self, offset: u64, len: u64) -> Result<(), String>;                    // căn lề BLOCK và giới hạn file; dùng cho Read và Trim
    pub fn submit_write(&mut self, offset: u64, data: &[u8]) -> Result<WriteToken, String>;   // kiểm căn lề, giới hạn file, và INV-10; đánh dấu vùng ngay
    pub fn complete_write(&mut self, token: WriteToken);                                       // từ đây Read thấy dữ liệu
    pub fn submit_sync(&mut self) -> SyncToken;
    pub fn complete_sync(&mut self, token: SyncToken);                                         // làm bền mọi lần ghi đã hoàn tất trước lúc submit_sync
    pub fn read(&self, offset: u64, len: u32) -> Vec<u8>;                                      // stable phủ bởi các lần ghi đã hoàn tất
    pub fn trim(&mut self, offset: u64, len: u64);                                             // vùng đọc ra byte 0 và bền ngay; gỡ dấu INV-10 của vùng; không làm bền thứ gì khác
    pub fn crash(&mut self, rng: &mut Rng, profile: &CrashProfile);                            // xem dưới
    pub fn poke(&mut self, offset: u64, data: &[u8]);                                          // ghi thẳng vào stable, không kiểm gì; chỉ để test dựng đĩa hỏng
}
impl DiskView for SimDisk;
```

  - `SyncToken` và `WriteToken` là kiểu mờ do việc này đặt.
  - `submit_write`: `offset` và `data.len()` là bội của `BLOCK`, `data` khác rỗng, vùng nằm trong file. Sai một trong các điều đó: trả lỗi có chuỗi bắt đầu bằng `IO:`. Vùng chạm một khối đang mang dấu INV-10: trả lỗi có chuỗi bắt đầu bằng `INV-10:`. Khi trả lỗi, đĩa không đổi. Khi nhận, mọi khối của vùng có offset từ `SEG_BASE` được đánh dấu ngay; vùng dưới `SEG_BASE` không bao giờ bị đánh dấu.
  - `check_range` trả lỗi có chuỗi bắt đầu bằng `IO:` khi `offset` hoặc `len` không là bội của `BLOCK`, `len` bằng 0, hoặc vùng vượt cỡ file. Bên gọi kiểm mỗi `Read` và mỗi `Trim` bằng hàm này trước khi gọi `read` hoặc `trim`.
  - `read` và `DiskView::read_at` trả `stable` phủ bởi các lần ghi đã hoàn tất, theo thứ tự nộp. `read_at` nhận vùng bất kỳ trong file, không đòi căn lề. Cả hai hoảng loạn khi vùng vượt cỡ file.
  - `DiskView::is_stable` trả `true` khi không lần ghi chưa bền nào (đã nộp hay đã hoàn tất) chạm vào vùng.
  - `trim`: phần nằm trong vùng của mọi lần ghi chưa bền bị bỏ. Vùng sai căn lề hoặc ngoài file là lỗi lập trình (panic).
  - `complete_write` và `complete_sync` với token lạ, token đã dùng, hoặc token cấp trước lần `crash` gần nhất là lỗi lập trình (panic).
  - `crash`: duyệt các lần ghi chưa bền theo thứ tự nộp. Mỗi lần ghi nhận độc lập một số phận theo `rng` và `profile`: mất hẳn (`lose_pct`), rách phần đầu (`torn_pct`), rách lỗ chỗ (`holes_pct`), còn lại là áp trọn. Rách phần đầu áp một tiền tố có độ dài bội của 512 byte, dài từ 512 byte và ngắn hơn lần ghi. Rách lỗ chỗ xét từng khúc 512 byte, mỗi khúc được áp với xác suất một nửa. Sau đó danh sách lần ghi chưa bền rỗng, mọi `Sync` đang chờ bị bỏ, và mọi dấu INV-10 bị xoá.
  - `poke` ghi thẳng vào `stable`: không kiểm căn lề, không kiểm và không đặt dấu INV-10, không qua danh sách lần ghi chưa bền. Chỉ test dùng nó, để dựng một đĩa có byte hỏng. Vùng vượt cỡ file là lỗi lập trình (panic).
  - Đĩa lưu thưa theo khối bằng `BTreeMap`: vùng chưa ghi đọc ra byte 0 và không tốn bộ nhớ. Được gộp các lần ghi đã hoàn tất thành một lớp phủ theo khối như `sim.md` mục 3 cho phép.
- **Nghiệm thu:**
  1. Lần ghi đã nộp mà chưa hoàn tất: `read` thấy dữ liệu cũ. Sau `complete_write`: thấy dữ liệu mới.
  2. Ghi đã hoàn tất mà chưa sync, rồi `crash` với `lose_pct = 100`: thấy dữ liệu cũ.
  3. Ghi, `submit_sync`, ghi lần hai, `complete_sync`, rồi `crash` với `lose_pct = 100`: lần ghi đầu còn, lần ghi hai mất.
  4. `crash` với `torn_pct = 100`: phần được áp là một tiền tố có độ dài bội của 512, dài từ 512 byte, ngắn hơn lần ghi.
  5. `crash` với `holes_pct = 100`: mỗi khúc 512 byte hoặc mang trọn dữ liệu mới, hoặc giữ trọn dữ liệu cũ. Qua 100 seed có ít nhất một kết quả không phải là tiền tố.
  6. Lần ghi đã nộp mà chưa hoàn tất cũng nhận số phận: `crash` với cả ba số bằng 0 thì sau đó `read` thấy dữ liệu mới.
  7. `submit_write` sai căn lề hoặc vượt cỡ file trả lỗi bắt đầu bằng `IO:`. `check_range` cũng vậy.
  8. INV-10: nộp ghi lần hai vào một khối đã nộp, ở offset từ `SEG_BASE`, trả lỗi bắt đầu bằng `INV-10:`. Cùng việc đó ở offset dưới `SEG_BASE` thì được nhận. Sau `trim` vùng đó thì ghi lại được. Sau `crash` thì ghi lại được.
  9. `trim`: vùng đọc ra byte 0 ngay; sau `crash` với `lose_pct = 100` vẫn là byte 0. Một lần ghi khác đã hoàn tất mà chưa sync, nằm ngoài vùng, vẫn mất ở lần `crash` đó.
  10. `is_stable` trả `false` cho vùng có lần ghi chưa bền chạm tới, `true` sau `complete_sync` phủ lần ghi đó, và `true` cho vùng vừa `trim`.
  11. Cùng seed, cùng chuỗi thao tác cho cùng nội dung đĩa sau crash.
  12. `poke` lên một khối đã bền, ở offset từ `SEG_BASE`: `read` thấy byte mới ngay, `is_stable` vẫn `true`, và lần `crash` sau đó không đổi chúng.
- **Bất biến liên quan:** INV-10, INV-13.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-1.1, T-1.4, T-1.5.

### T-1.7 `Model` và `Checker`

- **Mục tiêu:** Mô hình tham chiếu và các quy tắc kiểm ở `sim.md` mục 6.
- **Đọc trước:** `sim.md` mục 5, 6; `invariants.md` nhóm A.
- **Chạm file:** `crates/emberkv-sim/src/model.rs`, `crates/emberkv-sim/src/checker.rs`.
- **Hợp đồng:**

```rust
// model.rs
pub struct ModelConfig { pub read_faults: bool }
pub struct Violation { pub inv: &'static str, pub detail: String }       // inv ví dụ "INV-3"

pub struct Model { /* riêng tư */ }
impl Model {
    pub fn new(cfg: ModelConfig) -> Model;
    pub fn on_send(&mut self, req_no: u64, op: &Op, now: Time, phase: Phase, bad: bool);   // theo thứ tự tới máy
    pub fn on_reply(&mut self, req_no: u64, resp: &Response, now: Time) -> Result<(), Violation>;
    pub fn on_no_reply(&mut self, req_no: u64);                          // kết nối của request đã đóng: sẽ không có trả lời
    pub fn on_crash(&mut self);                                          // nhóm cache về rỗng; lệnh ghi đang ở "đã gửi" thành "không rõ"; thôi chờ mọi trả lời
    pub fn on_clean_restart(&mut self);
    pub fn observe_after_restart(&mut self, class: Class, key: &[u8], resp: &Response, now: Time) -> Result<(), Violation>;
    pub fn unanswered(&self) -> Vec<u64>;
}

// checker.rs
pub const CHECK_EVERY: u32 = 64;
pub const CHECK_FULL_EVERY: u32 = 4096;
pub struct Checker { /* riêng tư */ }
impl Checker {
    pub fn new(model: Model, check_every: u32) -> Checker;
    pub fn on_request(&mut self, conn: u64, req_id: u32, op: &Op, now: Time, phase: Phase, bad: bool);
    pub fn on_reply(&mut self, conn: u64, req_id: u32, resp: &Response, now: Time) -> Result<(), Violation>;
    pub fn on_conn_closed(&mut self, conn: u64);
    pub fn on_crash(&mut self);
    pub fn on_clean_restart(&mut self);
    pub fn observe_after_restart(&mut self, class: Class, key: &[u8], resp: &Response, now: Time) -> Result<(), Violation>;
    pub fn unanswered(&self) -> Vec<(u64, u32)>;                         // (conn, req_id)
    pub fn after_step(&mut self, m: &dyn Machine, disk: &dyn DiskView) -> Result<(), Violation>;
    pub fn check_now(&mut self, m: &dyn Machine, disk: &dyn DiskView) -> Result<(), Violation>;
}
```

  - `Model` hiện thực đúng `sim.md` mục 6, 6.1, 6.2, 6.3, 6.6 và 6.7: ba trạng thái của lệnh ghi, tập ứng viên, bảng xét value theo thứ tự, cách chốt theo quan sát, bảng mã lỗi.
  - Value do workload sinh ra mang số thứ tự của lệnh PUT trong 8 byte đầu. `Model` dùng số đó để biết một trả lời ứng với lệnh ghi nào, rồi so trọn value. `Model` giữ độ dài và CRC32C của value, không giữ cả value: một seed dài ghi hàng trăm MB, và nhiều tiến trình chạy cùng lúc.
  - `on_send`: `req_no` tăng dần theo thứ tự tới máy. `now` là lúc request tới, dùng để tính hạn. `phase` là `Machine::phase()` đọc ngay trước khi đưa request vào máy. `bad` đúng khi workload cố ý gửi lệnh sai.
  - `on_reply`: `now` là lúc `Reply` được phát, dùng để xét hết hạn.
  - `ModelConfig::read_faults` ghi nhận kịch bản có tiêm lỗi đọc hay không. Nó không đổi quy tắc nào: `ERR_CORRUPT` luôn là vi phạm.
  - `observe_after_restart` kiểm theo `sim.md` mục 6.2 nếu lần gọi gần nhất là `on_crash`, theo mục 6.3 nếu là `on_clean_restart`.
  - `Checker` giữ `Model` và ánh xạ (`conn`, `req_id`) sang `req_no`. `on_conn_closed` gọi `Model::on_no_reply` cho mọi request chưa có trả lời của kết nối đó. `on_reply` cho một cặp (`conn`, `req_id`) không đang chờ trên một kết nối còn mở trả `INV-22`; cho request của kết nối đã đóng thì bỏ qua. `on_crash` và `on_clean_restart` coi mọi kết nối là đã đóng rồi gọi hàm cùng tên của `Model`.
  - `after_step` đếm bước. Ở bước là bội của `CHECK_FULL_EVERY` nó gọi `m.check_invariants(disk)`; nếu không, ở bước là bội của `check_every` nó gọi `m.check_quick(disk)` (`sim.md` mục 6.4). `check_now` gọi ngay `m.check_invariants(disk)`. Cả hai bỏ qua khi `m.phase()` là `Booting` hoặc `Stopped`. Chuỗi lỗi `INV-n: …` thành `Violation` có `inv` là ID đó (tra trong bảng 24 ID); chuỗi không bắt đầu bằng một ID đã biết thành `inv = "INV-?"`.
- **Nghiệm thu:** mỗi dòng là một unit test đưa vào `Model` hoặc `Checker` một chuỗi sự kiện viết tay.
  1. GET sau PUT trả đúng value: không vi phạm.
  2. GET trả value của lệnh PUT cũ hơn: `INV-3`.
  3. GET trả value có chữ ký của key khác: `INV-2`. Value có chữ ký đúng mà phần còn lại sai một byte: `INV-2`.
  4. PUT với `ttl_s = 10` gửi lúc `wall_s = 1000`. GET được trả value lúc 1009: không vi phạm. Lúc 1010: `INV-5`.
  5. Nhóm cache trả `NOT_FOUND` cho key vừa PUT: không vi phạm. Nhóm bền làm vậy: `INV-3`.
  6. Sau crash, key bền về bản cũ hơn bản đã xác nhận: `INV-1`. Về bản đã gửi nhưng chưa xác nhận: không vi phạm, và mô hình nhận bản đó làm hiện tại.
  7. Sau crash, key cache trả value: `INV-4`. Sau khi quan sát xong, một GET trả value của lệnh PUT nhóm cache tới trước lần crash đó: `INV-4`.
  8. Sau tắt êm, key bền khác mô hình: `INV-1`. Key cache trả bản cũ: `INV-3`.
  9. Một request có hai trả lời: `INV-22`. `unanswered` liệt kê đúng request chưa có trả lời.
  10. `ERR_CORRUPT` cho bất kỳ lệnh nào: `INV-23`, cả khi `read_faults = true`.
  11. PUT nhận `ERR_FULL`, rồi GET trả value của lệnh PUT đứng trước nó: không vi phạm. GET trả value của chính lệnh bị từ chối: `INV-6`.
  12. GET trả value của một lệnh PUT tới sau nó: `INV-6`.
  13. Sau crash, key bền mang value của một lệnh đã nhận mã lỗi: `INV-6`.
  14. Lệnh ghi không có trả lời vì kết nối đóng: GET kế tiếp được trả value của nó hoặc của lệnh đứng trước. Đã thấy value của lệnh đứng trước rồi lại thấy value của nó: `INV-6`. Đã thấy value của nó rồi lại thấy value của lệnh đứng trước: `INV-3`.
  15. `ERR_NOT_READY` cho request gửi khi `phase` là `Booting`: không vi phạm; khi là `Ready`: `INV-23`. `ERR_SHUTTING_DOWN` cho request gửi khi `Draining`: không vi phạm; khi `Ready`: `INV-23`.
  16. `ERR_FULL` cho PUT và cho DELETE nhóm bền: không vi phạm. Cho GET hoặc cho DELETE nhóm cache: `INV-23`.
  17. `ERR_BAD_REQUEST`, `ERR_TOO_LARGE`, `ERR_WRONG_SHARD` cho lệnh có `bad = true`: không vi phạm. Cho lệnh có `bad = false`: `INV-23`.
  18. `NOT_FOUND` cho một lệnh PUT: `INV-23`.
  19. `Checker::after_step` với một máy giả đếm số lần bị gọi: với bản mặc định của `check_quick`, `check_invariants` được gọi đúng một lần sau mỗi `check_every` bước, và không được gọi khi máy giả ở `Booting`. Một máy giả có `check_quick` riêng, chạy 8 192 bước với `check_every = 64`: `check_quick` được gọi 126 lần, `check_invariants` 2 lần. Máy giả trả `Err("INV-7: x")` thành `Violation` có `inv == "INV-7"`.
  20. `Checker::on_reply` cho một (`conn`, `req_id`) chưa từng gửi: `INV-22`. Sau `on_conn_closed`, request chưa có trả lời của kết nối đó không còn trong `unanswered`.
- **Bất biến liên quan:** INV-1 đến INV-6, INV-22, INV-23.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-1.4.

### T-1.8 `Workload`, kịch bản, `Runner` chưa có crash, `Harness`, kiểm tất định

- **Mục tiêu:** Vòng lặp của bộ mô phỏng chạy được với một máy không lỗi, và cho cùng kết quả ở hai lần chạy cùng seed.
- **Đọc trước:** `sim.md` mục 1, 2, 5, 6 (đoạn mở đầu), 6.4 đến 6.6, 8.
- **Chạm file:** `crates/emberkv-sim/src/workload.rs`, `crates/emberkv-sim/src/scenario.rs`, `crates/emberkv-sim/src/runner.rs`, `crates/emberkv-sim/src/harness.rs`, `crates/emberkv-sim/src/toy.rs`, `crates/emberkv-sim/tests/toy.rs`.
- **Hợp đồng:**

```rust
// scenario.rs
pub const DEFAULT_SCENARIO: &str = "toy";
pub struct Scenario {
    pub name: &'static str,
    pub steps: u32,              // số bước của một seed
    /* tham số của workload, của đĩa và của lỗi được tiêm: do việc này đặt, các việc sau thêm dần */
}
pub fn scenario(name: &str) -> Option<Scenario>;
pub fn scenario_names() -> Vec<&'static str>;

// workload.rs
pub enum WorkItem {
    Request { conn: u64, req_id: u32, op: Op, bad: bool },   // bad: lệnh cố ý sai (sim.md mục 6.7)
    CloseConn { conn: u64 },
}
pub struct Workload { /* riêng tư */ }
impl Workload {
    pub fn new(sc: &Scenario, rng: Rng) -> Workload;
    pub fn next_item(&mut self) -> (u64, WorkItem);       // quãng chờ (nano giây ảo) kể từ việc trước, và việc kế tiếp
    pub fn keys(&self, class: Class) -> Vec<Vec<u8>>;     // mọi key của một nhóm
    pub fn reset_conns(&mut self);                        // sau crash hoặc tắt êm: mọi kết nối cũ coi như đã đóng
}

// runner.rs
pub struct Failure { pub seed: u64, pub scenario: String, pub step: u64, pub violation: Violation, pub trace: Vec<String> }
pub struct Runner<M: Machine> { /* riêng tư */ }
impl<M: Machine> Runner<M> {
    pub fn new(sc: &Scenario, seed: u64, open: impl FnMut(Time, &mut Vec<Action>) -> M + 'static) -> Self;
    pub fn run(&mut self) -> Result<u32, Failure>;        // chạy hết số bước của kịch bản; trả digest
}
pub fn run_seed(sc: &Scenario, seed: u64) -> Result<u32, Failure>;     // dựng máy theo kịch bản rồi chạy một lần
pub fn check_seed(sc: &Scenario, seed: u64) -> Result<(), Failure>;    // chạy hai lần; digest khác nhau là Failure với INV-13

// toy.rs
pub enum ToyBug { None, StaleRead, WrongKey, AckBeforeSync, IgnoreTtl, NonDeterministic }
pub struct ToyConfig { pub bug: ToyBug, pub seed: u64, pub disk_bytes: u64 }
pub struct ToyStore { /* riêng tư */ }
impl ToyStore { pub fn open(cfg: ToyConfig, now: Time, out: &mut Vec<Action>) -> ToyStore; }
impl Machine for ToyStore;
```

  `Harness` (ở `crates/emberkv-sim/src/harness.rs`):

```rust
/// Chạy một máy với đĩa giả, không có workload. Dùng cho test ở crates/emberkv-sim/tests/.
pub struct Harness<M: Machine> { pub machine: M, pub disk: SimDisk, pub clock: Clock /* và phần riêng tư */ }
impl<M: Machine> Harness<M> {
    pub fn new(disk: SimDisk, clock: Clock, open: impl FnOnce(Time, &mut Vec<Action>) -> M) -> Self;
    pub fn request(&mut self, conn: u64, req_id: u32, op: Op);       // đưa vào máy rồi thực hiện các hành động phát ra
    pub fn step(&mut self) -> bool;                                  // hoàn tất I/O đang chờ lâu nhất rồi gọi tick; false nếu không còn I/O
    pub fn run_until_idle(&mut self);                                // lặp step tới khi không còn I/O và không còn WakeAt
    pub fn take_replies(&mut self) -> Vec<(u64, u32, Response)>;
    pub fn action_log(&self) -> &[String];                           // Debug của mọi hành động, theo thứ tự phát
    pub fn crash(self, rng: &mut Rng, profile: &CrashProfile) -> SimDisk;   // bỏ máy, trả đĩa sau crash
}
```

  - **Kịch bản.** `scenario` tra theo tên. Việc này tạo kịch bản `toy` và đặt `DEFAULT_SCENARIO` là `toy`. Ở việc này `toy` có cả hai nhóm key, có đóng và mở kết nối, chưa có crash.
  - **`Workload`** theo `sim.md` mục 5: tập key nhỏ, nhiều kết nối ảo, value mang chữ ký, `req_id` tăng dần trên từng kết nối, đóng và mở kết nối theo xác suất của kịch bản. Nó cũng mang bảng key của chế độ ép trùng tag: `hash_seed` cố định, `nbuckets = 64`, cho cả hai nhóm key, sinh bằng một test có `#[ignore]` rồi chép vào `workload.rs` dưới dạng hằng. Kịch bản dùng `nbuckets` khác thì việc tạo kịch bản đó sinh thêm bảng theo cùng cách.
  - **`Runner`** hiện thực vòng lặp ở `sim.md` mục 2, trừ phần gây crash ở bước 6 (T-1.9). Nó tự tạo `SimDisk` theo cỡ đĩa của kịch bản, một `Checker` với `check_every` của kịch bản (mặc định `CHECK_EVERY`), và một `Workload`. Từ `Rng::new(seed)` nó `fork` các dòng con theo một thứ tự cố định (workload, độ trễ đĩa, lỗi được tiêm). Máy được mở bằng hàm `open`; request chỉ được đưa vào sau khi `phase()` trả `Phase::Ready`.
  - Đồng hồ của `Runner`: `mono_ns` bắt đầu từ 0 và bằng thời điểm của sự kiện đang xử lý. `wall_s` bằng một mốc đầu cố định (do việc này chọn) cộng số giây tròn của `mono_ns` cộng tổng các quãng nhảy.
  - `SimDisk` từ chối một lệnh thì lần chạy trượt: chuỗi lỗi bắt đầu bằng `INV-10:` cho `inv` là `INV-10`; chuỗi bắt đầu bằng `IO:` cho nhãn `IO`.
  - Mỗi hành động được đưa vào một `Crc32c` bằng `Action::digest`, theo thứ tự phát ra. Giá trị cuối là `digest` của lần chạy.
  - Cuối lần chạy, `Runner` kiểm đủ trả lời theo `sim.md` mục 6.6.
  - `Failure::violation.inv` là ID bất biến, hoặc một trong ba nhãn ở `sim.md` mục 7: `FATAL` (máy phát `Fatal` ngoài lúc mở lại), `IO`, `PANIC`. `trace` là `Debug` của 50 sự kiện cuối. `Runner` chỉ đổi sự kiện ra chuỗi khi lần chạy trượt; trong lúc chạy nó giữ 50 sự kiện cuối ở dạng gọn (loại, kết nối, số request, nhóm, key, độ dài và 16 byte đầu của value).
  - `run_seed` dựng máy theo tên kịch bản: mọi kịch bản `toy` và `toy-*` dùng `ToyStore`, với `ToyConfig::seed` bằng seed của lần chạy và `disk_bytes` bằng cỡ đĩa của kịch bản.
  - **`Harness`.** `request` và `step` mỗi lần là một vòng `handle`, `tick`, thực hiện hành động, như bước 2 đến 5 ở `sim.md` mục 2. I/O hoàn tất theo đúng thứ tự nộp, không có độ trễ ngẫu nhiên và không có lỗi được tiêm. `run_until_idle` khi hết I/O mà còn `WakeAt` thì đưa `clock` tới mốc sớm nhất rồi gọi `tick`. `Harness` hoảng loạn với thông báo của `SimDisk` khi một lệnh I/O bị từ chối. `Fatal` và `Stopped` chỉ được ghi vào `action_log`.
  - **`ToyStore`** là máy để chạy vòng lặp trước khi có shard thật:
    - Hai `BTreeMap` trong bộ nhớ, mỗi nhóm key một cái.
    - Request được xử lý tuần tự theo thứ tự tới. Trong lúc một lệnh bền chờ đĩa, mọi request tới sau xếp hàng. Nhờ vậy lúc nào cũng có nhiều nhất một `Write` chưa bền.
    - GET và lệnh nhóm cache được trả lời ngay khi tới lượt.
    - PUT và DELETE nhóm bền: mã hoá một bản ghi log theo định dạng riêng của kho đồ chơi (có CRC32C), đệm byte 0 tới bội của `BLOCK`, phát một `Write` tại đuôi log. Khi `WriteDone` về thì phát `Sync`. Khi `SyncDone` về mới sửa `BTreeMap`, trả `OK`, và dời đuôi log.
    - Log bắt đầu ở offset `SEG_BASE`. Đuôi log luôn là bội của `BLOCK`, nên không khối nào bị nộp ghi hai lần trong một lần chạy (INV-10). Không còn chỗ trong `disk_bytes` thì lệnh bền nhận `ERR_FULL`.
    - Hạn của một PUT là `wall_s` lúc request tới cộng `ttl_s` (cộng bão hoà); `ttl_s` bằng 0 là không có hạn. GET coi bản ghi là hết hạn khi hạn của nó không lớn hơn `wall_s` lúc trả lời (`sim.md` mục 6).
    - `ConnClosed`: request đang xếp hàng của kết nối đó vẫn được xử lý; chỉ `Reply` của chúng bị bỏ.
    - `phase()` theo `architecture.md` mục 4.2. `Shutdown`: từ chối request mới bằng `ERR_SHUTTING_DOWN`, làm xong hàng đang chờ, rồi phát `Stopped`.
    - `check_invariants` luôn trả `Ok(())`.
    - Ở việc này `open` coi đĩa là trống và sang `Ready` ngay, và mọi giá trị của `ToyBug` chạy như `None`. T-1.9 thêm phần đọc lại log và năm lỗi.
- **Nghiệm thu:**
  1. `Workload`: cùng kịch bản và cùng seed cho cùng dãy việc. Value của mỗi PUT dài từ 8 byte và mang một số thứ tự riêng ở 8 byte đầu. `req_id` không lặp lại trên một kết nối. Không request nào dùng kết nối đã đóng.
  2. Bảng key ép trùng tag: có ít nhất 8 bộ cho mỗi nhóm key; mỗi bộ gồm 3 key khác nhau, cùng `bucket` và cùng `tag` khi tính bằng `key_hash` với `hash_seed` cố định và `nbuckets = 64`.
  3. Test tích hợp gọi `run_seed` của `toy` với seed 0 đến 19: đều trả `Ok`.
  4. Hai lần `run_seed` cùng seed cho cùng `digest`. Seed 0 và seed 1 cho `digest` khác nhau. `check_seed` trả `Ok`.
  5. Ba máy giả viết trong test: máy không bao giờ trả lời làm `run` trượt với `INV-22`; máy phát `Fatal` làm trượt với `FATAL`; máy phát một `Write` có `offset` lẻ làm trượt với `IO`. `Failure` mang đúng seed, tên kịch bản và bước trượt; `trace` có không quá 50 dòng.
  6. `Harness` với `ToyStore`: sau `request` một PUT bền thì chưa có trả lời. Sau `run_until_idle`, `take_replies` trả đúng một `Ok`, và `action_log` có một `Write` rồi một `Sync`.
  7. `Harness::crash` với `lose_pct = 100` sau một PUT bền chưa `SyncDone`: đĩa trả về đọc ra byte 0 ở vùng của lần ghi đó.
  8. `scenario("toy")` trả kịch bản có tên `toy`. `scenario("khong-co")` trả `None`. `DEFAULT_SCENARIO == "toy"`.
  9. `ToyStore` nhận `Shutdown` khi một PUT bền đang chờ đĩa: `phase()` trả `Draining`, và một GET tới lúc đó nhận `ERR_SHUTTING_DOWN`. Khi I/O hoàn tất: PUT nhận `OK`, rồi máy phát `Stopped` và `phase()` trả `Stopped`.
- **Bất biến liên quan:** INV-10, INV-13, INV-22.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-1.5, T-1.6, T-1.7.

### T-1.9 Crash và mở lại; kho đồ chơi với năm lỗi cấy

- **Mục tiêu:** Bộ mô phỏng gây crash, mở lại máy, và chứng minh nó bắt được năm lỗi cấy vào kho đồ chơi.
- **Đọc trước:** `sim.md` mục 3, 4, 6.1, 6.2, 8, 10.
- **Chạm file:** `crates/emberkv-sim/src/runner.rs`, `crates/emberkv-sim/src/toy.rs`, `crates/emberkv-sim/src/scenario.rs`, `crates/emberkv-sim/tests/toy.rs`.
- **Hợp đồng:**
  - **Crash trong `Runner`** (`sim.md` mục 2 bước 6, mục 4, mục 6.2). Theo xác suất của kịch bản, sau một bước bất kỳ:
    1. Gọi `Checker::check_now`.
    2. Gọi `SimDisk::crash` với `CrashProfile` của kịch bản. Bỏ máy và mọi sự kiện trong hàng.
    3. Gọi `Checker::on_crash` và `Workload::reset_conns`.
    4. Mở máy mới bằng hàm mở máy. Xử lý sự kiện I/O và `WakeAt` cho tới khi `phase()` trả `Phase::Ready`. Trong lúc này workload không sinh request. Máy phát `Fatal` ở bước này, hoặc hàng sự kiện rỗng mà máy chưa `Ready`: lần chạy trượt với ID `INV-19` (kho không mở lại được).
    5. Gọi `Checker::check_now` ngay khi máy sang `Ready`.
    6. GET mọi key của cả hai nhóm (`Workload::keys`) trên một kết nối dành riêng. Chờ đủ trả lời. Đưa từng trả lời cho `Checker::observe_after_restart`. Hàng sự kiện rỗng mà chưa đủ trả lời: vi phạm INV-22.
    7. Cho workload chạy tiếp.

    Crash cũng có thể rơi vào bước 4, 5 hoặc 6; khi đó làm lại từ bước 1.
  - **`ToyStore` đọc lại log.** `open` đặt `phase()` là `Booting` và phát `Read` lần lượt từ `SEG_BASE`. Bản ghi hợp lệ được áp vào `BTreeMap` nhóm bền, rồi đọc tiếp. Gặp khối không chứa bản ghi hợp lệ, hoặc hết đĩa: đuôi log là offset của khối đó. Vẫn ở `Booting`, kho ghi byte 0 lên `RECORD_MAX` byte (độ dài lớn nhất của một bản ghi) tính từ đuôi, ít hơn nếu gần hết đĩa, `Sync`, rồi `Trim` vùng đó để được ghi lại (INV-10); chỉ khi đó máy mới sang `Ready`. Lý do: sau đuôi có thể còn phần sót của lần ghi cuối bị rách; một bản ghi ngắn hơn ghi sau đó chỉ phủ phần đầu, và sau crash kế tiếp phần còn lại có thể được đọc như một bản ghi hợp lệ, làm mất dữ liệu đã xác nhận. Crash giữa lúc xoá để lại cùng đuôi, nên lần mở sau xoá lại. Nhóm cache bắt đầu rỗng. Request tới khi `Booting` nhận `ERR_NOT_READY`.
  - **Năm lỗi.** `ToyConfig::bug` chọn lỗi. Chữ "đôi khi" dùng một `Rng` riêng của kho, khởi tạo từ `ToyConfig::seed`, với xác suất do việc này chọn sao cho nghiệm thu 4 đạt.

| `ToyBug` | Hành vi | Bất biến phải bị báo |
|---|---|---|
| `StaleRead` | Đôi khi GET trả value trước đó của key, nếu key đã bị ghi đè kể từ lần mở kho gần nhất. Value trước đó không được dựng lại từ log lúc mở kho | INV-3 |
| `WrongKey` | Đôi khi GET trả value còn hạn của một key khác cùng nhóm | INV-2 |
| `AckBeforeSync` | Lệnh bền sửa `BTreeMap` và trả `OK` ngay khi phát `Write`, không chờ `SyncDone`. Mọi thứ khác giữ nguyên | INV-1 |
| `IgnoreTtl` | GET không xét hạn | INV-5 |
| `NonDeterministic` | Các `Reply` phát trong cùng một lần `handle` đi qua một `HashMap` chuẩn và ra theo thứ tự duyệt của nó. Đây là chỗ duy nhất trong bộ mô phỏng được dùng `HashMap` chuẩn | INV-13 |

  - **Kịch bản.** `toy` bật crash với cả bốn số phận, 20% lệnh PUT có TTL từ 1 đến 60 giây, và đồng hồ nhảy. Thêm năm kịch bản `toy-StaleRead`, `toy-WrongKey`, `toy-AckBeforeSync`, `toy-IgnoreTtl`, `toy-NonDeterministic`: cùng tham số với `toy`, trừ hai điều. Một: `ToyBug`. Hai: không đóng kết nối giữa chừng, để vi phạm đầu tiên của mỗi lỗi luôn mang đúng bất biến ở bảng trên. Hai điều kiện trong bảng (kể từ lần mở kho gần nhất, và còn hạn) cũng vì lý do đó: thiếu chúng thì một số ít seed của `toy-StaleRead` báo INV-1, và của `toy-WrongKey` báo INV-3. Kịch bản `toy` và `toy-*` không gửi lệnh cố ý sai.
  - Lỗi của kho đồ chơi là cờ trong code, không phải file vá. Seed của các kịch bản `toy-*` không được đưa vào `crates/emberkv-sim/regressions.txt`.
- **Nghiệm thu:** các test nằm ở `crates/emberkv-sim/tests/toy.rs`.
  1. `ToyStore` qua `Harness`: PUT bền, `run_until_idle`, `crash` với `lose_pct = 100`, mở lại: GET trả đúng value. PUT bền chưa `SyncDone`, `crash` với `lose_pct = 100`, mở lại: GET trả trạng thái trước lệnh đó.
  2. Lần ghi cuối bị rách phần đầu, rồi bị rách lỗ chỗ (hai test): mở lại không hoảng loạn; ghi tiếp, crash, mở lại lần nữa: dữ liệu đã xác nhận của cả hai lần chạy còn đủ.
  3. Test gọi `check_seed` của `toy` với seed 0 đến 49: đều trả `Ok`.
  4. Với từng kịch bản `toy-StaleRead`, `toy-WrongKey`, `toy-AckBeforeSync`, `toy-IgnoreTtl`, `toy-NonDeterministic`: duyệt `check_seed` từ seed 0, seed trượt đầu tiên nhỏ hơn 200, và `violation.inv` lần lượt là `INV-3`, `INV-2`, `INV-1`, `INV-5`, `INV-13`.
  5. Chạy lại một seed trượt cho đúng cùng bước trượt và cùng thông báo, trừ `toy-NonDeterministic`.
  6. Một máy giả phát `Fatal` ở lần mở lại sau crash: lần chạy trượt với `INV-19`. Một máy giả đếm số lần bị gọi: `check_invariants` được gọi một lần ngay khi nó sang `Ready` sau mỗi lần mở lại, trước request GET đầu tiên.
- **Bất biến liên quan:** INV-1, 2, 3, 4, 5, 13, 19.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-1.8.

### T-1.10 Dòng lệnh, `--jobs`, `scripts/sim.sh`

- **Mục tiêu:** Chạy bộ mô phỏng từ dòng lệnh và từ script cổng.
- **Đọc trước:** `sim.md` mục 7; `process/PROCESS.md` mục 3.
- **Chạm file:** `crates/emberkv-sim/src/cli.rs`, `crates/emberkv-sim/src/main.rs`, `crates/emberkv-sim/src/lib.rs`, `crates/emberkv-sim/tests/cli.rs`, `scripts/sim.sh`.
- **Hợp đồng:**
  - Dòng lệnh, đầu ra và mã thoát đúng `sim.md` mục 7.
  - `cli.rs` có `pub fn run(args: &[String]) -> i32`: phân tích tham số, chạy, trả mã thoát. `main.rs` chỉ gom tham số của tiến trình, gọi `emberkv_sim::cli::run`, rồi thoát với mã đó. Phần phân tích tham số có từ chặng 0 trong `main.rs` và phần đọc `regressions.txt` có từ chặng 0 trong `lib.rs` đều được chuyển vào `cli.rs`, để test gọi được chúng mà không cần chạy chương trình.
  - `--seed` và `--regressions` gọi `check_seed` cho từng seed. `--seeds` gọi `check_seed` cho 1 000 seed đầu của dải và `run_seed` cho các seed còn lại.
  - `--jobs <n>`, mặc định 1: tiến trình cha chia dải seed, sinh `n` tiến trình con của chính chương trình (`std::env::current_exe()`), mỗi tiến trình con chạy một phần của dải; cha gom kết quả. Seed trượt được báo luôn là seed trượt nhỏ nhất của cả dải, nên kết quả không phụ thuộc `--jobs`. Cách cha và con trao đổi do việc này chọn.
  - Máy hoảng loạn trong một lần chạy được bắt bằng `std::panic::catch_unwind` và báo như một seed trượt với nhãn `PANIC`.
  - `scripts/sim.sh` đúng `sim.md` mục 7, thay bản của chặng 0. Nó vẫn bắt đầu bằng `set -euo pipefail`, chạy được từ bất kỳ thư mục nào trong repo, và gọi `cargo run --release -p emberkv-sim -- ...`.
- **Nghiệm thu:** các tiêu chí sau chạy bằng lệnh; dòng cuối của lệnh được dán vào báo cáo việc.
  1. `emberkv-sim --seeds 0..2000 --scenario toy` in dòng cuối `PASS 2000`, mã thoát 0.
  2. Với từng lỗi trong năm lỗi: `emberkv-sim --seeds 0..200 --scenario toy-<tên lỗi>` thoát với mã 1, và `inv=` của dòng `FAIL` lần lượt là INV-3, INV-2, INV-1, INV-5, INV-13.
  3. Khi trượt, chương trình in dòng `FAIL` có seed, kịch bản, bước, bất biến, rồi 50 sự kiện cuối. `emberkv-sim --seed <seed đó> --scenario <kịch bản đó>` in lại đúng dòng `FAIL` đó (trừ `toy-NonDeterministic`).
  4. `--seeds 0..2000 --jobs 4` cho cùng dòng cuối và cùng mã thoát với `--jobs 1`. Với `toy-StaleRead`, hai cách cho cùng dòng `FAIL`.
  5. Tham số sai và tên kịch bản không có: in cách dùng, mã thoát 2.
  6. `emberkv-sim --regressions` in `PASS` kèm đúng số dòng seed của `regressions.txt`.
  7. `scripts/sim.sh quick` in dòng cuối `SIM OK` kèm 200 cộng số seed trong `regressions.txt`.
  8. Khi `docs/STATE.md` ghi chặng đang mở là 1: `scripts/sim.sh full` chạy đúng dòng `sim-full` ở mục "Cổng chặng" của file này, ghi `target/sim-full.log`, và in dòng cuối `SIM OK` kèm 2 000 cộng số seed trong `regressions.txt`.
  9. `SIM_FULL_SEEDS=50 SIM_SCENARIO=toy scripts/sim.sh full` in `SIM OK` kèm 50 cộng số seed trong `regressions.txt`. Chỉ đặt một trong hai biến: thoát với mã 2.
  10. `SIM_FULL_SEEDS=200 SIM_SCENARIO=toy-StaleRead scripts/sim.sh full` thoát khác 0 và không in `SIM OK`.
- **Bất biến liên quan:** INV-13.
- **Review:** không cần.
- **Phụ thuộc:** T-1.9.

## Cổng chặng

- `scripts/check.sh` in `CHECK OK`.
- `scripts/sim.sh full` chạy mọi dòng `sim-full` dưới đây và in `SIM OK` kèm tổng số seed.
- sim-full: 2000 toy
- Với từng lỗi trong năm lỗi của kho đồ chơi, `emberkv-sim --seeds 0..200 --scenario toy-<tên lỗi>` thoát với mã 1 và dòng `FAIL` nêu đúng bất biến ở bảng của T-1.9.
- Review T-1.1, T-1.6, T-1.7, T-1.8, T-1.9 đạt.

## Rủi ro và điều cần người quyết

- **Mô hình sai thì mọi thứ sau đó vô nghĩa.** Đây là lý do T-1.7, T-1.8 và T-1.9 phải review, và lý do có năm lỗi cấy. Khi đóng chặng, người nên đọc `model.rs` và `checker.rs`.
- **`AckBeforeSync` khó bắt.** Nó chỉ lộ ra khi crash rơi đúng giữa lúc trả lời và lúc sync. Nếu 200 seed không bắt được thì tăng xác suất crash trong kịch bản, không tăng số seed.
- **`NonDeterministic` cần hai trả lời trong một lần `handle`.** Điều đó xảy ra khi có request xếp hàng sau một lệnh bền đang chờ đĩa. Nếu 200 seed không bắt được thì cho request tới dày hơn so với độ trễ đĩa trong kịch bản, không tăng số seed.
