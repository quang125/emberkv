# Bộ mô phỏng tất định

Bộ mô phỏng chạy code thật của `emberkv-core` với đĩa giả, đồng hồ giả và client giả. Một seed quyết định toàn bộ một lần chạy. Đây là cổng kiểm tra chính của dự án.

Hiện thực: khung ở chặng 1; mở rộng dần ở mỗi chặng sau. Code nằm ở `crates/emberkv-sim/`: `src/lib.rs` chứa mọi module, `src/main.rs` chỉ nhận tham số dòng lệnh rồi gọi vào thư viện.

Trong file này, "máy" là bất cứ thứ gì hiện thực trait `Machine` (`architecture.md` mục 4.1): shard thật, hoặc kho đồ chơi của chặng 1.

## 1. Thành phần

| Thành phần | Làm gì |
|---|---|
| `Rng` | Bộ sinh số giả ngẫu nhiên tự viết (xoshiro256**), khởi tạo từ seed. Nguồn ngẫu nhiên duy nhất |
| `Clock` | Đồng hồ ảo: `mono_ns` và `wall_s`. Chỉ tiến khi bộ mô phỏng cho tiến, không bao giờ lùi |
| `SimDisk` | Đĩa giả của một shard: nhớ lần ghi nào đã bền, làm mất và làm rách lần ghi khi crash, kiểm hợp đồng I/O của lõi |
| `Workload` | Sinh request từ nhiều kết nối ảo |
| `Model` | Mô hình tham chiếu: kho "đúng theo định nghĩa", viết đơn giản nhất có thể |
| `Checker` | So trả lời của máy với mô hình; gọi `check_quick` và `check_invariants` (mục 6.4) |
| `Runner` | Vòng lặp: chọn sự kiện kế tiếp, đưa vào máy, thực hiện hành động |
| `Harness` | Chạy một máy với đĩa giả, không có workload. Dùng cho test ở `crates/emberkv-sim/tests/` |
| `ToyStore` | Kho đồ chơi của chặng 1, để chứng minh bộ kiểm bắt được lỗi trước khi có shard thật |

Chữ ký của từng thành phần nằm ở `docs/stages/stage-1.md`.

## 2. Vòng lặp của Runner

`Runner` nhận một kịch bản, một seed và một hàm mở máy kiểu `FnMut(Time, &mut Vec<Action>) -> M`. Nó gọi hàm này lúc bắt đầu, và gọi lại để mở máy mới sau mỗi lần crash hoặc tắt êm. Máy được coi là đã sẵn sàng khi `phase()` trả `Phase::Ready`.

Sau mỗi lần mở lại (sau crash hoặc sau tắt êm), `Runner` gọi `check_invariants` ngay khi máy sang `Ready`, trước khi GET mọi key (mục 6.2, 6.3). Nếu máy phát `Fatal` trong lúc mở lại thì lần chạy trượt với ID `INV-19`: kho phải mở lại được từ những gì đã bền.

Hàng sự kiện là một cây sắp theo (thời điểm ảo, số thứ tự phát sinh). Lặp, mỗi vòng là một bước:

1. Lấy sự kiện có khoá nhỏ nhất. Đặt đồng hồ bằng thời điểm của nó.
2. Nếu là request của client: ghi vào mô hình là "đã gửi", rồi gọi `handle`. Nếu là đóng kết nối: báo cho `Checker`, rồi gọi `handle` với `ConnClosed`.
3. Nếu là I/O hoàn tất: cập nhật `SimDisk`, rồi gọi `handle` với `ReadDone`, `WriteDone` hoặc `SyncDone`.
4. Gọi `tick`. Bộ mô phỏng gọi `tick` sau từng sự kiện; `emberkv-uring` gọi sau mỗi lô sự kiện (`architecture.md` mục 4.3).
5. Thực hiện từng hành động theo thứ tự, và đưa từng hành động vào `digest` của lần chạy (mục 6.5):
   - `Reply`: đưa cho `Checker`.
   - `Read`, `Write`, `Sync`: nộp cho `SimDisk`, rồi xếp một sự kiện hoàn tất vào hàng, sau một độ trễ lấy từ `Rng`. `SimDisk` từ chối lệnh thì lần chạy trượt.
   - `Trim`: gọi `SimDisk::trim`, hoặc `trim_noop` khi tiêm lỗi (mục 4). Có hiệu lực ngay, không có sự kiện hoàn tất.
   - `WakeAt`: xếp một sự kiện rỗng tại thời điểm đó.
   - `Stopped`: máy đã dừng. `Runner` không đưa thêm sự kiện nào vào máy này. Nếu kịch bản đang tắt êm rồi mở lại (mục 4) thì `Runner` mở máy mới.
   - `Fatal`: dừng. Lần chạy trượt. Trong lúc mở lại, ID của lần trượt là `INV-19`.
6. Gọi `Checker::after_step` (mục 6.4). Rồi theo xác suất của kịch bản: gây crash (mục 4), hoặc cho `wall_s` nhảy tới.

Không có luồng, không có thời gian thật, không có `HashMap` chuẩn trong bộ mô phỏng. Ngoại lệ duy nhất: `ToyStore` khi bật lỗi `NonDeterministic` (mục 8) dùng một `HashMap` chuẩn để cố ý phá tính tất định.

## 3. SimDisk

Trạng thái:

- `stable`: các byte đã bền. Vùng chưa từng ghi đọc ra byte 0.
- Danh sách các lần ghi chưa bền, theo thứ tự nộp. Mỗi lần ghi ở một trong hai bước: đã nộp mà chưa hoàn tất, hoặc đã hoàn tất mà chưa được fsync.
- Tập khối đang mang dấu INV-10.

Hành vi:

| Thao tác | Hành vi |
|---|---|
| `Write` | Lúc nộp: kiểm căn lề, giới hạn file và INV-10, rồi đánh dấu vùng. Lúc hoàn tất: từ đây `Read` thấy dữ liệu |
| `Read` | Trả `stable` phủ lên bởi các lần ghi đã hoàn tất, theo thứ tự nộp |
| `Sync` | Khi hoàn tất, làm bền mọi lần ghi đã hoàn tất **trước lúc `Sync` được nộp** |
| `Trim` | Vùng đọc ra byte 0 và bền ngay. Phần nằm trong vùng của mọi lần ghi chưa bền bị bỏ. Dấu INV-10 của vùng được gỡ. Không lần ghi nào khác được làm bền |

API của `SimDisk` cho các thao tác trên (hợp đồng đầy đủ ở `docs/stages/stage-1.md`, T-1.6):

```rust
pub fn submit_write(&mut self, offset: u64, data: &[u8]) -> Result<WriteToken, String>;   // kiểm căn lề, giới hạn file, và INV-10; đánh dấu vùng ngay
pub fn complete_write(&mut self, token: WriteToken);                                       // từ đây Read thấy dữ liệu
pub fn submit_sync(&mut self) -> SyncToken;
pub fn complete_sync(&mut self, token: SyncToken);                                         // làm bền mọi lần ghi đã hoàn tất trước lúc submit_sync
pub fn read(&self, offset: u64, len: u32) -> Vec<u8>;                                      // stable phủ bởi các lần ghi đã hoàn tất
pub fn trim(&mut self, offset: u64, len: u64);                                             // vùng đọc ra byte 0 và bền ngay; gỡ dấu INV-10 của vùng; không làm bền thứ gì khác
pub fn crash(&mut self, rng: &mut Rng, profile: &CrashProfile);                            // xem dưới
```

**Kiểm hợp đồng của lõi.** `SimDisk` kiểm luôn hai điều. Vi phạm thì lần chạy trượt ngay.

- `offset` và `len` của `Read`, `Write`, `Trim` là bội của `BLOCK` và nằm trong file.
- INV-10: trong một lần chạy (từ lúc mở tới lúc dừng hoặc crash), một khối có offset từ `SEG_BASE` đã được nộp lệnh ghi thì không được nộp lệnh ghi lần nữa, cho tới khi vùng chứa nó được `Trim`. `SimDisk` tự đánh dấu mọi lần ghi có offset từ `SEG_BASE` ngay lúc nộp. `Runner` không cần biết lần ghi thuộc dòng nào. Vùng superblock (offset dưới `SEG_BASE`) được ghi lại tự do.

Dấu INV-10 chỉ bị gỡ bởi `trim` và `trim_noop` (cho vùng đó) và bởi `crash` (toàn bộ).

`trim_noop` (từ T-3.5) mô phỏng một `Trim` không có tác dụng: nó chỉ gỡ dấu INV-10 của vùng; nội dung và danh sách lần ghi chưa bền không đổi. Trên đĩa thật, lỗi của `Trim` bị bỏ qua và một `Trim` có thể mất theo lần mất điện, nên lõi phải đúng cả khi nội dung cũ còn nguyên.

**Khi crash.** Mỗi lần ghi chưa bền (đã nộp chưa hoàn tất, hoặc đã hoàn tất chưa fsync) nhận độc lập một trong bốn số phận theo `Rng`:

| Số phận | Điều xảy ra |
|---|---|
| Mất hẳn | Không byte nào được áp |
| Được áp trọn | Cả lần ghi vào `stable` |
| Rách phần đầu | Chỉ một tiền tố được áp, cắt ở bội của 512 byte |
| Rách lỗ chỗ | Một tập con ngẫu nhiên các khúc 512 byte được áp |

Các lần ghi được áp theo thứ tự nộp. Xác suất của từng số phận lấy từ `CrashProfile` của kịch bản. Sau đó danh sách lần ghi chưa bền rỗng, mọi `Sync` đang chờ bị bỏ, và **mọi dấu INV-10 bị xoá**: INV-10 được kiểm trong từng lần chạy. Nhờ vậy sau khôi phục, lõi được ghi lại các khối từ đuôi D0 trở đi.

**Kiểm superblock (INV-19, từ chặng 3).** Trước mỗi crash và sau mỗi `SyncDone`, `Runner` giải mã hai superblock (offset 0 và 4096, `formats.md` mục 8.1) trên phần đã bền, và đòi ít nhất một bản hợp lệ. Một bản được tính là hợp lệ khi cả 4096 byte của nó đã bền (`is_stable`) và nó giải mã đúng. Không có bản nào là vi phạm INV-19. Phép kiểm bắt đầu khi kho đã được tạo xong, tức hai superblock của `format` đã bền. Hai phép kiểm nữa, cũng là INV-19: khi máy nộp một `Write` chạm một bản, bản kia phải đã bền, hợp lệ và có `sb_seq` lớn nhất trong các bản đang bền và hợp lệ (một `Write` chạm cả hai bản cũng là vi phạm); và khi máy sang `Ready` sau khi mở, bản có `sb_seq` lớn nhất trên đĩa (như một lần đọc thấy) phải đã bền. Bản hỏng thật, bản rách do crash và lần mở đầu sau `format` không bị báo oan, vì chỉ bản đã bền và giải mã đúng mới được tính.

**Dựng đĩa hỏng trong test.** `SimDisk::poke` ghi thẳng vào `stable` mà không qua phép kiểm nào. Chỉ test dùng nó, để tạo byte hỏng thật trên đĩa giả.

**Bộ nhớ.** Đĩa giả lưu thưa theo khối: vùng chưa ghi không tốn bộ nhớ. Với lần chạy không có `Sync` (chỉ nhóm cache), `SimDisk` được gộp các lần ghi đã hoàn tất thành một lớp phủ theo khối thay vì giữ danh sách dài vô hạn; hành vi quan sát được không đổi.

## 4. Lỗi được tiêm

| Lỗi | Cách mô phỏng | Từ chặng |
|---|---|---|
| Crash | Bỏ máy, bỏ mọi sự kiện trong hàng. Mỗi lần ghi chưa bền nhận một trong bốn số phận ở mục 3. Rồi mở máy mới trên đĩa đó và kiểm theo mục 6.2 | 1 (kho đồ chơi), 3 (shard thật) |
| Ghi rách | Rách phần đầu: chỉ một tiền tố của lần ghi được áp, cắt ở bội của 512 byte | 1 (kho đồ chơi), 3 (shard thật) |
| Rách lỗ chỗ | Một tập con ngẫu nhiên các khúc 512 byte của lần ghi được áp | 1 (kho đồ chơi), 3 (shard thật) |
| Mất lần ghi chưa fsync | Lần ghi chưa bền bị bỏ khi crash | 1 (kho đồ chơi), 3 (shard thật) |
| Lật bit khi đọc | Một bit trong bộ đệm trả về bị lật, theo xác suất nhỏ | 4 |
| Đọc lỗi | `ReadDone` trả lỗi | 4 |
| Đọc chậm | Độ trễ lớn bất thường cho một `Read` | 4 |
| `Trim` không có tác dụng | Với một `Trim` của máy, theo xác suất, `Runner` gọi `SimDisk::trim_noop` thay cho `trim` | 3 |
| Đồng hồ nhảy | `wall_s` tiến một quãng lớn, để thử hết hạn | 1 (kho đồ chơi), 2 (shard thật) |
| Crash giữa checkpoint | Crash ở từng bước của `architecture.md` mục 12.3 | 6 |
| Crash giữa lúc dọn | Crash ở từng bước của `architecture.md` mục 14.3, và ngay trước một lượt dọn | 7 |
| Tắt êm rồi mở lại | Gửi `Shutdown`, chờ `Stopped`, mở máy mới, rồi kiểm theo mục 6.3 | 6 |

Lỗi đọc là **thoáng qua**: dữ liệu trên đĩa giả không đổi, chỉ kết quả của một lần đọc bị làm hỏng (lật bit hoặc trả lỗi). Bộ mô phỏng không bao giờ làm hỏng hai lần đọc liên tiếp của cùng một vùng. Cụ thể: bộ mô phỏng nhớ khối nào đã được một lệnh `Read` của máy đọc tới, và một lệnh `Read` chỉ bị làm hỏng khi chưa khối nào của nó từng được đọc như vậy. Một khối trở lại trạng thái chưa được đọc khi một lần ghi vào nó hoàn tất, khi nó bị `Trim`, và khi crash. Các lần đọc của `check_invariants` qua `DiskView` không bị làm hỏng và không được tính. Trạng thái "khối đã được đọc" nằm ở `Runner`, bên cạnh dòng ngẫu nhiên của lỗi được tiêm; `SimDisk::read` luôn trả dữ liệu đúng và `Runner` làm hỏng kết quả trước khi đưa `ReadDone` vào máy. Nhờ vậy `SimDisk::read` giữ được `&self`.

Nhờ vậy lần đọc lại (`architecture.md` mục 18) không bao giờ bị làm hỏng: nó trả đúng dữ liệu đang có trên đĩa giả. Điều này đúng cả khi hai thao tác cùng đọc một khối, và cả khi lần đọc đầu hỏng vì dữ liệu trên đĩa không hợp lệ thật (vết rách của một lần ghi chưa bền sau crash) chứ không phải vì lỗi được tiêm. Do đó `ERR_CORRUPT` không bao giờ hợp lệ trong mô phỏng (mục 6.7), và lỗi đọc được tiêm không bao giờ là lý do để máy phát `Fatal`. Lỗi đọc được tiêm cả khi máy đang `Booting`.

Vết rách sau crash là dữ liệu không hợp lệ thật. Khi khôi phục, lõi đọc lại vùng đó một lần rồi xử lý theo luật chạy lại D0; `read_retries` tăng ở đó, còn `err_corrupt` thì không (`architecture.md` mục 13.2). Bộ mô phỏng không kiểm giá trị của các bộ đếm lỗi.

Lỗi ghi và lỗi fsync không được tiêm ở bản đầu: lõi coi chúng là lỗi chết.

## 5. Workload

- Một tập key nhỏ (mặc định 64 đến 4096 key) để các lệnh đụng nhau thường xuyên.
- Tỷ lệ lệnh, tỷ lệ hai nhóm, phân bố cỡ value và phân bố TTL lấy từ kịch bản.
- Value mang chữ ký: 8 byte đầu là số thứ tự của lệnh PUT, little-endian. Phần còn lại lấy từ `Rng`. Value luôn dài từ 8 byte. Nhờ vậy `Checker` biết chính xác GET trả về bản nào.
- Kịch bản dùng value lớn (phần lớn từ 2 đến 8 KiB) để segment đầy nhanh. Số bước của một seed là tham số của kịch bản, chọn sao cho RAM quay vòng ít nhất ba lần.
- Cấu hình shard dùng trong mô phỏng rất nhỏ để việc đẩy, dọn và hết chỗ xảy ra liên tục: `cache-ram` dùng `ram_segs = 16`; `cold-read`, `cache-ssd`, `ckpt`, `cleaner` dùng `ram_segs = 32`; `all` dùng `ram_segs` không dưới `RAM_SEGS_MIN_SSD`. Số segment SSD và số bucket cũng nhỏ, ví dụ 256 segment SSD và 64 bucket.
- Trước chặng 7, chỗ của nhóm bền trên SSD chỉ tăng, không được thu hồi. Kịch bản của chặng 3 đến 6 chọn số segment SSD và tỷ lệ lệnh nhóm bền sao cho tới cuối seed nhóm bền chưa dùng hết phần nằm trên mức `LOW_WATER + LOW_WATER_SLACK`, và ở kịch bản có dòng cache trên SSD thì các dòng C còn ít nhất 16 segment. Nếu không, phần sau của seed chỉ còn `ERR_FULL`, và dòng cache trên SSD không còn chỗ để được thử. `cache-ssd` chỉ có 64 segment SSD, nên lệnh nhóm bền của nó chỉ chiếm vài phần trăm.
- Kết nối ảo được đóng và mở mới theo xác suất của kịch bản. Sau crash hoặc tắt êm, mọi kết nối cũ coi như đã đóng.
- Khi kịch bản bật, workload cố ý gửi lệnh sai (key rỗng, key hoặc value quá giới hạn, key của shard khác) và đánh dấu chúng cho mô hình (mục 6.7).
- Chế độ ép trùng tag: kịch bản cố định `hash_seed` và dùng một bảng key tính sẵn, gồm ít nhất 8 bộ, mỗi bộ 3 key trùng (bucket chính, tag) trong cùng một nhóm key, với `nbuckets` của kịch bản. Bảng được sinh một lần bằng một test có `#[ignore]` (vét cạn) rồi chép vào code dưới dạng hằng.

## 6. Mô hình và các quy tắc kiểm

Shard xử lý request tuần tự theo thứ tự tới. Với mỗi key, thứ tự áp dụng là thứ tự tới (khoá theo key bảo đảm điều này). Mô hình dựa trên thứ tự đó.

Với mỗi (nhóm, key), mô hình giữ danh sách các lệnh ghi theo thứ tự tới. Mỗi lệnh ở một trong ba trạng thái:

| Trạng thái | Nghĩa |
|---|---|
| Đã gửi | Đã tới máy, chưa có trả lời |
| Đã xác nhận | Đã nhận `OK` |
| Không rõ | Sẽ không bao giờ có trả lời: máy crash khi lệnh đang chờ (6.2), hoặc kết nối của lệnh đã đóng (6.7) |

Lệnh ghi nhận mã lỗi bị loại khỏi danh sách (6.7).

Kết quả của một lệnh ghi là: value của nó, với PUT chưa hết hạn; `NOT_FOUND`, với DELETE và với PUT đã hết hạn. Key chưa có lệnh ghi nào cũng cho `NOT_FOUND`.

Hết hạn được xét theo thời gian tại lúc `Reply` được phát. Hạn của một lệnh PUT tính từ lúc nó tới shard: `wall_s` lúc tới cộng `ttl_s` (cộng bão hoà); `ttl_s` bằng 0 là không có hạn. Bản ghi hết hạn khi hạn của nó không lớn hơn `wall_s` lúc trả lời. Đồng hồ ảo không lùi, nên mô hình không cần biết tới `wall_floor`.

### 6.1 Kiểm trả lời của GET

Gọi `W` là lệnh ghi cuối cùng trong danh sách của key mà tới trước lệnh GET. Tập ứng viên gồm `W`. Nếu `W` ở trạng thái không rõ thì thêm: các lệnh không rõ đứng liền trước nó, và lệnh đứng ngay trước chuỗi đó. Không có lệnh nào đứng trước thì thêm trạng thái "chưa có lệnh ghi".

| Nhóm | Trả lời được phép |
|---|---|
| Bền | Kết quả của một ứng viên. Khi không có lệnh không rõ: nếu `W` là PUT chưa hết hạn thì đúng value của `W`; nếu `W` là DELETE, đã hết hạn, hoặc không có `W` thì `NOT_FOUND` |
| Cache | Như nhóm bền, hoặc `NOT_FOUND` |

Trả value của một lệnh ghi cũ hơn `W` là vi phạm INV-3. Trả value của key khác là vi phạm INV-2. Trả bản ghi đã hết hạn là vi phạm INV-5. Trả value của một lệnh ghi tới sau lệnh GET là vi phạm INV-6.

Để một trả lời luôn cho cùng một kết luận, mô hình tìm lệnh PUT mang chữ ký của value được trả, rồi xét các dòng sau từ trên xuống. Dòng đầu tiên đúng quyết định kết quả:

| Điều kiện | Kết quả |
|---|---|
| Không lệnh PUT nào mang chữ ký đó, hoặc value không khớp trọn vẹn với value của lệnh đó (so độ dài và CRC32C là đủ), hoặc lệnh đó thuộc key khác hay nhóm khác | Vi phạm INV-2 |
| Lệnh đó thuộc nhóm cache và tới trước lần crash gần nhất | Vi phạm INV-4 |
| Lệnh đó tới sau lệnh GET, hoặc đã bị loại khỏi danh sách | Vi phạm INV-6 |
| Lệnh đó cũ hơn mọi ứng viên | Vi phạm INV-3 |
| Lệnh đó đã hết hạn | Vi phạm INV-5 |
| Còn lại: lệnh đó là một ứng viên | Hợp lệ |

Nhóm bền trả `NOT_FOUND` khi không ứng viên nào có kết quả `NOT_FOUND`: vi phạm INV-3.

Mã lỗi trong trả lời được xét theo mục 6.7. `ERR_CORRUPT` không bao giờ hợp lệ trong mô phỏng, kể cả khi kịch bản có lật bit hoặc đọc lỗi.

### 6.2 Kiểm sau crash

Khi crash, mọi lệnh ghi ở trạng thái đã gửi chuyển sang không rõ, và mọi request chưa có trả lời thôi được chờ. Từ lúc crash tới khi quan sát xong, workload không sinh request.

Sau khi máy mới sang `Ready`, bộ mô phỏng gọi `check_invariants` (6.4), rồi GET mọi key và chờ đủ trả lời.

- **Nhóm bền:** gọi `A` là lệnh ghi đã xác nhận gần nhất trên key. Trạng thái của key phải bằng kết quả của `A`, hoặc của một lệnh ghi nào đó tới sau `A` (lệnh đó chưa được xác nhận lúc crash, tức đang ở trạng thái không rõ). Đây chính là tập ứng viên ở 6.1. Trạng thái cũ hơn `A` là vi phạm INV-1. Trạng thái không ứng với lệnh ghi nào được phép, ví dụ value của một lệnh đã bị loại khỏi danh sách, là vi phạm INV-6. Sau khi kiểm, mô hình lấy trạng thái quan sát được làm trạng thái hiện tại (cách chốt ở 6.7).
- **Nhóm cache:** mọi key phải `NOT_FOUND` (INV-4). Danh sách lệnh ghi của mọi key cache được xoá. Từ đó, value của một lệnh ghi nhóm cache tới trước lần crash này mà hiện ra ở bất kỳ GET nào cũng là vi phạm INV-4 (bảng ở 6.1).

Value quan sát được ở nhóm bền đi qua cùng bảng ở 6.1, với một khác biệt: dòng "cũ hơn mọi ứng viên" cho INV-1 thay cho INV-3. `NOT_FOUND` khi không ứng viên nào có kết quả `NOT_FOUND` cũng là INV-1.

### 6.3 Kiểm sau tắt êm

Sau khi máy phát `Stopped`, `Runner` mở máy mới, chờ `Ready`, rồi làm như ở 6.2: gọi `check_invariants` và GET mọi key.

- **Nhóm bền:** đúng bằng trạng thái trong mô hình, tức kết quả của một ứng viên. Khác đi là vi phạm INV-1.
- **Nhóm cache:** đúng bản mới nhất, hoặc `NOT_FOUND`. Bản cũ hơn là vi phạm INV-3.

### 6.4 Kiểm cấu trúc

Máy có hai mức kiểm:

| Hàm | Kiểm gì | Gọi khi nào |
|---|---|---|
| `check_quick(disk)` | Mọi bất biến cấu trúc, nhưng với mỗi bản ghi chỉ đọc phần đầu và key: không đọc value, không tính CRC | Sau mỗi `check_every` bước của kịch bản |
| `check_invariants(disk)` | Như trên, và mọi điều kiện hợp lệ ở `formats.md` mục 6, kể cả CRC | Sau mỗi `CHECK_FULL_EVERY` bước; trước mỗi lần crash; và sau mỗi lần mở lại, ngay khi máy sang `Ready`, trước khi GET mọi key |

`check_every` là 64 (`CHECK_EVERY`), riêng các kịch bản từ `cold-read` trở đi là 256. Bước nào tới hạn cả hai thì chỉ gọi `check_invariants`. Khi máy đang `Booting` hoặc đã `Stopped` thì các lần kiểm theo bước và trước crash bị bỏ qua.

Phải tách hai mức vì bản đầy đủ đọc và tính CRC mọi bản ghi còn sống, tới vài chục MB mỗi lần. Gọi nó sau mỗi 64 bước thì một seed tốn hàng chục giây, và cổng 100 000 seed không chạy nổi.

Hai hàm kiểm các bất biến có ghi "cấu trúc" ở `invariants.md` (INV-7, 8, 9, 11, 12, 15, 16, 17, 18, 20, 24) bằng cách đọc thẳng ảnh RAM và đĩa giả. Đĩa giả được đọc qua `DiskView`: `read_at` cho nội dung, `is_stable` cho biết một vùng đã bền chưa (dùng cho INV-17 và INV-18). Chuỗi lỗi trả về bắt đầu bằng ID bất biến, ví dụ `INV-7: …`.

Mỗi chặng thêm phần kiểm cho các bất biến bắt đầu có hiệu lực ở chặng đó:

| Việc | Thêm vào hai hàm kiểm |
|---|---|
| T-2.6 | INV-7, INV-8, INV-15 |
| T-3.3 | INV-11, INV-16, INV-17, INV-18 |
| T-4.3 | INV-9, INV-24; INV-7 và INV-8 đọc bản ghi nguội qua `DiskView` |
| T-5.4 | INV-16 mở rộng cho dòng C |
| T-6.1 | Vế `ckpt_lsn <= install_mark <= durable_lsn < next_lsn` của INV-11 |
| T-6.5 | INV-20 |
| T-7.5 | INV-12; INV-18 khi có bản chép của bộ dọn |

INV-19 không nằm trong bộ kiểm cấu trúc: `Runner` kiểm nó trên đĩa giả (mục 3). Kho đồ chơi không có cấu trúc để kiểm: `check_invariants` của nó luôn trả `Ok(())`, và nó dùng `check_quick` mặc định.

### 6.5 Kiểm tính tất định

`digest` của một lần chạy là CRC32C của mọi hành động theo thứ tự phát ra (`Action::digest`). Một seed được kiểm bằng cách chạy hai lần: hai `digest` phải giống nhau (INV-13). Lần chạy nào chạy đôi: mục 7.

### 6.6 Kiểm đủ trả lời

Tại hai thời điểm, mọi request đã gửi phải có đúng một trả lời (INV-22):

- khi máy phát `Stopped`;
- ở cuối mỗi lần chạy. Lúc đó `Runner` ngừng sinh request và xử lý tiếp các sự kiện còn trong hàng, cho tới khi mọi request có trả lời, hoặc hàng rỗng, hoặc đã thêm số bước bằng số bước của kịch bản. Bước của một lần mở máy và bước gửi GET quan sát sau mở lại (mục 6.2) không tính vào số bước thêm này. Mỗi lần mở máy có giới hạn riêng là `OPEN_STEPS` bước: quá số đó mà máy chưa `Ready` thì lần chạy trượt với `INV-19`.

Không tính request của kết nối đã đóng và request đang chờ lúc crash. Một request nhận hai trả lời, hoặc một `Reply` không ứng với request nào đang chờ trên một kết nối còn mở, cũng là vi phạm INV-22. `Reply` cho request của một kết nối đã đóng bị bỏ qua.

### 6.7 Trả lời lỗi và lệnh không có trả lời

- Lệnh ghi nhận mã khác `OK` thì không có hiệu lực và bị loại khỏi danh sách lệnh ghi của key. Từ đó, hiệu lực của nó hiện ra ở bất cứ đâu, kể cả sau crash, là vi phạm INV-6.
- Lệnh ghi không nhận được trả lời vì kết nối đã đóng có kết quả không rõ: mô hình giữ cả hai khả năng (có hiệu lực, không có hiệu lực) cho tới khi một GET quan sát được, rồi chốt theo quan sát. Đây là cùng cơ chế với việc chốt trạng thái sau crash ở 6.2.
- Chốt theo quan sát: ứng viên khớp với trả lời trở thành đã xác nhận, và các lệnh không rõ đứng sau nó trong tập ứng viên bị loại khỏi danh sách. Nhiều ứng viên cùng khớp thì lấy lệnh tới sau cùng. Trả lời khớp với trạng thái "chưa có lệnh ghi" thì mọi lệnh không rõ của tập ứng viên bị loại. `NOT_FOUND` từ nhóm cache trong lúc chạy (6.1) không chốt gì, vì nhóm cache được phép mất bản ghi.

Mã lỗi hợp lệ theo hoàn cảnh:

| Mã | Chỉ hợp lệ khi |
|---|---|
| `ERR_NOT_READY` | Trước khi shard sang `Ready` |
| `ERR_SHUTTING_DOWN` | Sau `Shutdown` |
| `ERR_FULL` | Cho PUT, và cho DELETE nhóm bền |
| `ERR_BAD_REQUEST`, `ERR_TOO_LARGE`, `ERR_WRONG_SHARD` | Workload cố ý gửi lệnh sai |
| `ERR_CORRUPT` | Không bao giờ |

Mã lỗi ngoài các trường hợp đó là vi phạm INV-23.

Mô hình xét hai dòng đầu của bảng theo `phase()` của máy, đọc ngay trước khi request được đưa vào: `ERR_NOT_READY` hợp lệ khi đó là `Booting`; `ERR_SHUTTING_DOWN` hợp lệ khi đó là `Draining` hoặc `Stopped`.

Mỗi lệnh chỉ nhận trả lời đúng loại của nó: GET nhận value hoặc `NOT_FOUND`; PUT và DELETE nhận `OK`; `STATS` nhận văn bản bộ đếm; cộng các mã lỗi hợp lệ ở bảng trên. Trả lời khác loại, ví dụ `NOT_FOUND` cho PUT, cũng là vi phạm INV-23.

## 7. Dòng lệnh

```
emberkv-sim --seed <n> [--steps <số bước>] [--scenario <tên>]      một seed, in vết khi trượt
emberkv-sim --seeds <a>..<b> [--scenario <tên>] [--jobs <n>]       nhiều seed
emberkv-sim --regressions                                          chạy mọi seed trong regressions.txt
```

- Dải `<a>..<b>` gồm các seed từ `a` tới `b - 1`.
- Không truyền `--scenario` thì dùng kịch bản mặc định (xem dưới).
- Số bước của một seed là tham số của kịch bản. `--steps` thay số đó cho một lần chạy `--seed`, để gỡ lỗi.
- Kiểm tính tất định (chạy mỗi seed hai lần, so `digest`, mục 6.5): `--seed` và `--regressions` chạy đôi mọi seed; `--seeds` chạy đôi 1 000 seed đầu của dải và chạy một lần các seed còn lại.
- `--jobs` chạy nhiều seed song song bằng nhiều tiến trình. Mỗi lần chạy vẫn một luồng. Kết quả không phụ thuộc `--jobs`.
- `--seeds` in một dòng tiến độ sau mỗi 1 000 seed, kèm thời gian trung bình của một seed: thời gian thật đã trôi nhân `--jobs` chia số seed đã chạy. Chỉ phần dòng lệnh đo thời gian này; kết quả của một seed không phụ thuộc nó.
- Tốc độ là một phần của cổng: 100 000 seed ở 2 giây mỗi seed trên 8 lõi đã mất khoảng 7 giờ. Kịch bản nào có trung bình trên 2 giây mỗi seed (bản release) thì đo xem thời gian đi vào đâu và sửa chỗ đó trước khi chạy cổng chặng. Không giảm số seed của cổng để bù. Hai chỗ thường tốn nhất: số lần gọi `check_invariants`, và tốc độ của `crc32c`.
- `--regressions` đọc `crates/emberkv-sim/regressions.txt`. Mỗi dòng có dạng `<seed> <kịch bản> # <BUG-n hoặc ghi chú>`; dòng trống và dòng bắt đầu bằng `#` bị bỏ qua.
- Mọi seed qua: trước dòng cuối in thêm `durable puts ok: <a>, after a reopen: <b>` (tổng số lệnh PUT nhóm bền nhận `OK`, và riêng số lệnh nhận `OK` sau lần mở lại đầu tiên trong cùng seed; hai số này cũng được so ở kiểm tính tất định và cộng dồn qua `--jobs`); dòng cuối vẫn là `PASS <số seed>`, mã thoát 0. Với `--seeds` chạy từ 100 seed trở lên trên một kịch bản có gửi PUT nhóm bền và có mở lại máy, nếu một trong hai số bằng 0 thì lần chạy trượt với thông báo lỗi và mã thoát 1 (lỗi của từng seed vẫn được báo trước). Lần chạy ít seed hơn, `--regressions`, và kịch bản không có cả hai điều kiện trên không chịu phép kiểm này.
- Có seed trượt: in báo cáo của seed trượt nhỏ nhất rồi thoát với mã 1. Báo cáo gồm một dòng `FAIL seed=<n> scenario=<tên> step=<bước> inv=<ID> <chi tiết>`, tiếp theo là 50 sự kiện cuối, mỗi sự kiện một dòng ngắn hơn 300 ký tự.
- `<ID>` là ID của bất biến bị vi phạm. Máy phát `Fatal` trong lúc mở lại được báo `inv=INV-19` (mục 2).
- Ba trường hợp trượt không gắn với bất biến nào dùng nhãn riêng: `FATAL` (máy phát `Fatal` ngoài lúc mở lại), `IO` (lệnh I/O sai căn lề hoặc ngoài file), `PANIC` (máy hoảng loạn).
- Tham số sai hoặc tên kịch bản không có: in cách dùng, mã thoát 2.

Kịch bản mặc định là hằng `DEFAULT_SCENARIO` trong `crates/emberkv-sim/src/scenario.rs`. Việc tạo kịch bản của một chặng đổi `DEFAULT_SCENARIO` trong cùng commit:

| Việc | `DEFAULT_SCENARIO` thành |
|---|---|
| T-1.8 | `toy` |
| T-2.6 | `cache-ram` |
| T-3.5 | `durable-basic` |
| T-4.4 | `cold-read` |
| T-5.5 | `cache-ssd` |
| T-6.5 | `ckpt` |
| T-7.5 | `all` |

Seed làm một kịch bản trượt vì bug được chép vào `crates/emberkv-sim/regressions.txt` và ở lại đó mãi (`process/PROCESS.md` mục 3). Seed của kịch bản `toy-*` và của lỗi cấy (mục 10) không được đưa vào file này.

**`scripts/sim.sh quick`** chạy `emberkv-sim --seeds 0..200 --jobs $(nproc)` (không truyền `--scenario`), rồi `emberkv-sim --regressions`.

**`scripts/sim.sh full`** làm ba bước:

1. Đọc số chặng đang mở từ `docs/STATE.md`.
2. Trong `docs/stages/stage-<N>.md` của chặng đó, lấy mọi dòng khớp `^- sim-full: [0-9]+ [a-z0-9-]+$`. Với mỗi dòng, theo thứ tự trong file, chạy `emberkv-sim --seeds 0..<số> --scenario <tên> --jobs $(nproc)`.
3. Chạy `emberkv-sim --regressions`.

Không có dòng nào khớp thì chỉ chạy `--regressions`. Biến môi trường `SIM_FULL_SEEDS` và `SIM_SCENARIO` (phải đặt cả hai) thay toàn bộ các dòng bằng một cặp; chỉ đặt một trong hai thì script thoát với mã 2. `full` ghi toàn bộ đầu ra vào `target/sim-full.log`, kể cả các dòng tiến độ sau mỗi 1 000 seed.

Quy tắc chung của hai lệnh:

- Dừng ở lần gọi `emberkv-sim` đầu tiên trượt và thoát khác 0.
- Dòng cuối khi qua: `SIM OK <tổng số seed đã chạy>`. Tổng này là tổng các số ở các dòng `PASS`; seed chạy đôi vẫn tính một.
- Ở chặng 0 chưa có bộ mô phỏng: `emberkv-sim` chỉ hiểu `--regressions`, và cả hai lệnh chỉ chạy `--regressions`. Bản đầy đủ theo mục này có từ T-1.10 (`docs/stages/stage-1.md`).

Trong spec chặng, mỗi dòng dạng `- sim-full: <số seed> <kịch bản>` nằm ở mục "Cổng chặng": một dòng cho kịch bản của chặng, thêm một dòng cho mỗi kịch bản cũ phải còn qua. Chuỗi `- sim-full:` ở đầu dòng không được xuất hiện ở chỗ nào khác của spec. Câu văn nhắc tới nó phải viết giữa dòng.

## 8. Kịch bản

Mỗi kịch bản là một bộ tham số có tên, khai báo trong `crates/emberkv-sim/src/scenario.rs`. Mỗi chặng thêm kịch bản của mình:

| Kịch bản | Bật gì | Từ chặng |
|---|---|---|
| `toy` | Kho đồ chơi không lỗi; cổng của chặng 1 | 1 |
| `toy-<tên lỗi>` | Kho đồ chơi bật một trong năm lỗi cấy; phải trượt | 1 |
| `cache-ram` | Chỉ nhóm cache, không SSD, `ram_segs = 16`, đồng hồ nhảy, có chế độ ép trùng tag | 2 |
| `durable-basic` | Thêm nhóm bền, crash, ghi rách, rách lỗ chỗ. Value lớn để segment D0 quay vòng thường xuyên. Có chế độ ép một lô vắt qua hai segment rồi crash đúng lúc đó, và chế độ crash đôi: sau lần crash ấy chỉ chạy vài lệnh bền rồi crash lần nữa | 3 |
| `cold-read` | `ram_segs = 32`, RAM nhỏ hơn dữ liệu, đọc nguội, lật bit và đọc lỗi (cả lúc `Booting`), đọc chậm, crash, có chế độ ép trùng tag | 4 |
| `cache-ssd` | Dòng cache trên SSD, 64 segment SSD, `ram_segs = 32`, TTL từ 1 giây đến 2 ngày, đồng hồ nhảy mạnh, lật bit, đọc lỗi, crash, có chế độ ép trùng tag | 5 |
| `ckpt` | `ram_segs = 32`. Checkpoint dày, crash giữa checkpoint, tắt êm. Chỉ mục từ 16 trang trở lên (`nbuckets` từ 1024), `ckpt_pages_per_tick = 1`, RAM nhỏ hơn dữ liệu, có đọc chậm, dòng cache trên SSD bật với hạn còn lại từ 600 giây, workload có DELETE và PUT lại trên nhóm cache, lật bit và đọc lỗi (cả lúc `Booting`) | 6 |
| `cleaner` | 64 segment SSD, `ram_segs = 32`, SSD gần đầy, RAM nhỏ hơn dữ liệu, có đọc chậm, lật bit và đọc lỗi, dọn liên tục, crash giữa lúc dọn, ép crash ngay trước một lượt dọn | 7 |
| `all` | Tất cả cùng lúc; `ram_segs` không dưới `RAM_SEGS_MIN_SSD` | 7 |

Tham số đầy đủ của từng kịch bản nằm ở việc tạo ra nó trong spec chặng.

Năm kịch bản `toy-<tên lỗi>`:

| Kịch bản | Lỗi của kho đồ chơi | Bất biến phải bị báo |
|---|---|---|
| `toy-StaleRead` | Đôi khi GET trả bản bị ghi đè trong cùng lần chạy | INV-3 |
| `toy-WrongKey` | Đôi khi GET trả value còn hạn của key khác | INV-2 |
| `toy-AckBeforeSync` | Trả `OK` cho lệnh bền trước `SyncDone` | INV-1 |
| `toy-IgnoreTtl` | GET trả bản ghi đã hết hạn | INV-5 |
| `toy-NonDeterministic` | Thứ tự hành động phụ thuộc thứ tự duyệt của một `HashMap` chuẩn | INV-13 |

## 9. Điều bộ mô phỏng không chứng minh được

- Hành vi thật của ổ SSD và của kernel. Việc này để cho các test trên đĩa thật từ chặng 4.
- Hiệu năng. Việc này để cho `emberkv-bench`.
- Lỗi của lớp `emberkv-uring`. Lớp này được giữ mỏng và có test tích hợp riêng.
- Dữ liệu đã bền mà hỏng thật trên đĩa, tức đọc lại vẫn hỏng. Trong mô phỏng, thứ duy nhất hỏng thật là các lần ghi chưa bền bị rách khi crash; lỗi đọc được tiêm là thoáng qua. Nhánh "bản ghi đã bền vẫn hỏng sau khi đọc lại" được phủ bằng test đơn vị với đĩa giả dựng tay.

## 10. Lỗi cấy

Lỗi cấy là một lỗi cố ý đưa vào code để chứng minh bộ mô phỏng bắt được nó. Có hai dạng.

**Chặng 1: cờ trong code.** Năm lỗi của kho đồ chơi là năm giá trị của `ToyBug`, chạy bằng kịch bản `toy-<tên lỗi>` (mục 8). Chúng không phải file vá.

**Từ chặng 2: file vá.**

- Mỗi lỗi cấy là một file vá `crates/emberkv-sim/mutants/<T-N.x>-<chữ>.patch`: đầu ra của `git diff`, với `<chữ>` là chữ cái của lỗi trong spec của việc (ví dụ `T-2.6-a.patch`).
- Ba dòng đầu của file là chú thích: `# scenario: <tên>`, `# seeds: <số seed tối đa>`, `# expect: <INV-a>[, INV-b]`. Dòng `expect` nêu một ID bất biến, hoặc nhiều ID cách nhau bằng dấu phẩy.
- `scripts/mutants.sh <T-N.x>|all` xử lý từng file vá của việc đó, hoặc mọi file vá với `all`:
  1. Tạo một bản sao của thư mục làm việc ở một đường dẫn cố định ngoài repo, `${TMPDIR:-/tmp}/emberkv-mutants/src`, xoá trắng trước mỗi lỗi. Bản sao gồm mọi file mà `git ls-files --cached --others --exclude-standard` liệt kê và đang tồn tại, với nội dung hiện có, kể cả thay đổi chưa commit. Không dùng `git worktree`: nó chỉ có commit cuối, trong khi cổng chạy trước khi việc được commit. Chép không giữ thời điểm sửa của file (không dùng `cp -p`): cargo xét thời điểm đó để quyết có build lại không, nên giữ nó thì lần chạy sau có thể dùng lại code của lỗi cấy trước.
  2. Áp file vá vào bản sao bằng `git apply`, đòi ít nhất một file của bản sao đã đổi, rồi build với `CARGO_TARGET_DIR` là `${TMPDIR:-/tmp}/emberkv-mutants/target`. Thư mục build được giữ giữa các lỗi, nên thư viện ngoài không phải build lại. Bản sao phải nằm ngoài repo: `git apply` chạy trong một thư mục con của repo có thể bỏ qua file vá mà không báo lỗi.
  3. Chạy `emberkv-sim --seeds 0..<seeds> --scenario <scenario>` trong bản sao.
  4. Đòi lần chạy thoát khác 0 với một trong các bất biến ở dòng `expect` trong thông báo trượt, tức ở `inv=` của dòng `FAIL` (mục 7).
  5. Xoá bản sao (giữ thư mục build).
- Thư mục làm việc không bị đổi.
- Dòng cuối khi mọi lỗi đều bị bắt: `MUTANTS OK <n>/<n>`. Có lỗi không bị bắt, hoặc có file vá không áp được: in tên file đó và thoát khác 0.
- Một lỗi cấy làm hỏng nhiều thứ cùng lúc, nên seed trượt đầu tiên có thể nêu một ID khác với dòng `expect` trong spec. Khi đó đọc vết của seed ấy. Nếu vi phạm đúng là hệ quả của lỗi cấy thì thêm ID đó (hoặc nhãn ở mục 7) vào dòng `expect`, và ghi một câu giải thích vào báo cáo việc; việc này không cần `D-n`. Nếu không giải thích được thì đó là một bug, theo `process/PROCESS.md` mục 10.2.
- `scripts/mutants.sh` được tạo ở T-2.6, việc đầu tiên dùng nó.
- Cổng chặng ghi theo dạng: "`scripts/mutants.sh T-2.6` in `MUTANTS OK 4/4`", với số lỗi của từng việc.
- Khi đóng chặng: chạy `scripts/mutants.sh all`. File vá không còn áp được thì làm mới nó, giữ nguyên ý của lỗi, trong commit `stage-N: close`.

Seed của kịch bản `toy-*` và của lỗi cấy không được đưa vào `crates/emberkv-sim/regressions.txt`.
