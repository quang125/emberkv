# Chặng 8: Nhiều shard

Trạng thái spec: NHÁP. Khi mở chặng, agent viết thêm "Chạm file" và "Hợp đồng" cho từng việc.

## Mục tiêu

Một tiến trình chạy nhiều shard, mỗi shard một luồng, một file, một cổng. Client tự băm key để gửi thẳng tới đúng shard. Lõi không đổi: mọi việc của chặng này nằm ở `emberkv-server`, `emberkv-client`, `emberkv-bench` và phần khởi động của `emberkv-uring`.

## Phạm vi

- Làm: tạo kho nhiều shard, luồng và ghim lõi, cổng theo shard, định tuyến ở client, tắt êm mọi shard, máy phát tải nhiều kết nối, phép đo H7.
- Không làm: chuyển dữ liệu giữa các shard, đổi số shard của một kho đã tạo, chia sẻ bất kỳ trạng thái nào giữa các shard.

`HELLO` đã có từ chặng 2 (`protocol.md` mục 4). Chặng này chỉ thêm phần định tuyến nhiều shard.

## Việc

### T-8.1 Tạo và mở kho nhiều shard

- **Mục tiêu:** `format` tạo `n` file; `run` mở đủ `n` file và từ chối kho không nhất quán.
- **Đọc trước:** `architecture.md` mục 17; `formats.md` mục 8.
- **Nghiệm thu:**
  1. `format --shards 4` tạo bốn file `shard-000.dat` đến `shard-003.dat`, cùng `store_id`, cùng `hash_seed`, cùng `nshards`, khác `shard_id`.
  2. `run` đọc superblock của từng file bằng `std::fs` trước khi sinh luồng shard, và từ chối khởi động khi: thiếu file; hai file khác `store_id` hoặc `hash_seed`; `shard_id` trong superblock không khớp tên file; `nshards` không khớp số file; `seg_size` hoặc `block` sai.
  3. `--ram-gb` được chia đều cho các shard; mỗi shard nhận ít nhất `RAM_SEGS_MIN_SSD` segment RAM, không đủ thì `run` báo lỗi và thoát với mã khác 0.
  4. `format --force` trên một thư mục đang có kho với số shard khác: mọi file `shard-*.dat` cũ bị xoá, chỉ còn đúng các file của kho mới.
- **Bất biến liên quan:** INV-21.
- **Review:** không cần.

### T-8.2 Mỗi shard một luồng

- **Mục tiêu:** Các shard chạy độc lập, không chia sẻ gì.
- **Đọc trước:** `architecture.md` mục 1, 3 (module `emberkv_uring::sys`), 16.
- **Nghiệm thu:**
  1. Mỗi shard có luồng riêng, ring riêng, file riêng, nghe ở cổng `port_base + shard_id`. `Driver::new` và `Driver::run` của một shard được gọi trên chính luồng của shard đó.
  2. `--pin` ghim luồng của shard `i` vào lõi thứ `i` trong danh sách lõi tiến trình được phép dùng; số shard lớn hơn số lõi thì báo lỗi khi có `--pin`. Việc ghim đi qua một hàm an toàn của `emberkv_uring::sys`; `emberkv-server` không gọi `libc` và vẫn có `#![forbid(unsafe_code)]`.
  3. Giữa các luồng shard không có `Mutex`, `RwLock`, kênh hay biến nguyên tử nào trên đường xử lý request. Thứ duy nhất dùng chung là cờ dừng. Kiểm bằng một script tìm `Mutex`, `RwLock`, `mpsc`, `Atomic` trong `crates/emberkv-uring/src` và `crates/emberkv-core/src`; chỉ cho phép cờ dừng. Script này là một bước thêm vào `scripts/lint-core.sh`, nên `scripts/check.sh` chạy nó trước mỗi commit.
  4. Một shard phát `Fatal`: cả tiến trình ghi lỗi ra stderr và thoát với mã khác 0, không cố tắt êm.
  5. Mỗi shard đi qua `Booting` độc lập; shard nào xong trước thì phục vụ trước.
- **Bất biến liên quan:** không có.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-8.1.

### T-8.3 Định tuyến ở client

- **Mục tiêu:** Client tính băm giống hệt server và gửi mỗi lệnh tới đúng shard.
- **Đọc trước:** `formats.md` mục 2; `protocol.md` mục 4, 5.
- **Nghiệm thu:**
  1. `Client::connect` gọi `HELLO` tới cổng gốc, rồi mở một kết nối tới mỗi shard.
  2. Client và server dùng chung một hàm chọn shard, `KeyHash::shard` của `emberkv-hash`; không crate nào viết lại phép tính đó. Test tích hợp: với 1 triệu key ngẫu nhiên GET qua client tới một kho 8 shard, không lệnh nào nhận `ERR_WRONG_SHARD`. Có thêm một bảng giá trị cố định viết tay cho `KeyHash::shard`.
  3. Gửi cố ý một key tới sai shard: nhận `ERR_WRONG_SHARD`; shard đó không tạo ô nào cho key.
  4. `HELLO` từ mọi shard trả cùng `nshards` và `hash_seed`, và mỗi shard trả đúng `shard_id` của mình.
  5. Gửi dồn qua `Pipeline` với key thuộc nhiều shard: mọi trả lời về đủ và khớp `req_id`.
  6. Key được phân bố đều: với 1 triệu key ngẫu nhiên và 8 shard, không shard nào lệch quá 1% so với trung bình.
- **Bất biến liên quan:** INV-21, INV-22.
- **Review:** không cần.
- **Phụ thuộc:** T-8.2.

### T-8.4 Tắt êm và khởi động lại cả kho

- **Mục tiêu:** Tín hiệu dừng làm mọi shard tắt êm; khởi động lại thì mọi shard ấm.
- **Đọc trước:** `architecture.md` mục 13.3, 13.4.
- **Nghiệm thu:**
  1. `SIGTERM`: mọi shard nhận `Shutdown`, tiến trình thoát với mã 0 sau khi shard cuối cùng phát `Stopped`.
  2. `SIGTERM` lần thứ hai trong lúc đang tắt: thoát ngay với mã khác 0. Lần mở sau, shard nào chưa tắt xong sẽ đi đường khôi phục sau crash, shard đã tắt xong đi đường ấm.
  3. Test tích hợp 4 shard: ghi lẫn hai nhóm, `SIGTERM`, mở lại, kiểm mọi key bền và key cache đã ở trên SSD.
  4. Test `kill -9` 100 vòng với 4 shard: không mất key bền đã xác nhận ở bất kỳ shard nào. Bản 100 vòng là test có `#[ignore]`, như ở `stage-4.md` mục "Phạm vi".
- **Bất biến liên quan:** INV-1, INV-4, INV-20.
- **Review:** không cần.
- **Phụ thuộc:** T-8.3.

### T-8.5 Máy phát tải nhiều shard và đo H7

- **Mục tiêu:** Đo ảnh hưởng của tải lệch lên kiến trúc mỗi lõi một shard.
- **Đọc trước:** `design.md` mục 5, 6.
- **Nghiệm thu:**
  1. `emberkv-bench mix` thêm `--threads`: mỗi luồng của máy phát giữ kết nối riêng tới mọi shard. Máy phát chạy trên các lõi khác với server khi có đủ lõi; nếu không, báo cáo ghi rõ điều đó.
  2. `scripts/bench.sh h7`: 8 shard, dữ liệu nằm gọn trong RAM, 95% GET, chạy hai lần với phân bố đều và Zipf 0,99, in thông lượng của mỗi lần và tỷ số. H7 là thông lượng của lần Zipf 0,99 chia thông lượng của lần phân bố đều.
  3. In thêm thông lượng theo từng shard ở lần chạy Zipf, để thấy shard nào nghẽn.
  4. Báo cáo ghi số lõi vật lý của máy. Máy có ít hơn 16 lõi thì ghi H7 là `CHƯA KẾT LUẬN` và chạy thêm cấu hình 4 shard.
  5. Chỉ áp khi máy có từ 8 lõi vật lý trở lên: thông lượng 8 shard với tải đều không thấp hơn 5 lần thông lượng 1 shard trên cùng máy (kiểm việc không chia sẻ gì); nếu thấp hơn, tìm nguyên nhân trước khi đóng chặng. Máy có ít lõi hơn thì bỏ qua nghiệm thu này và ghi lý do vào báo cáo.
- **Bất biến liên quan:** không có.
- **Review:** không cần.
- **Phụ thuộc:** T-8.4.

## Cổng chặng

- `scripts/check.sh` in `CHECK OK`.
- `scripts/sim.sh full` qua với các dòng dưới (lõi không đổi, nên đây là chạy lại để chắc không hồi quy).
- sim-full: 200000 all
- Test tích hợp nhiều shard của T-8.3 và T-8.4 qua.
- Phép đo H7 đã chạy và có trong báo cáo đóng chặng (ngưỡng: không nhỏ hơn 80%).
- Review T-8.2 đạt.

## Rủi ro và điều cần người quyết

- **H7 gần như chắc chắn cần máy nhiều lõi.** Trên máy 8 lõi, server và máy phát tải tranh nhau CPU và con số không nói lên gì. Khi đó H7 được ghi `CHƯA KẾT LUẬN`; kết quả này không chặn việc đóng chặng.
- **Một shard nóng.** Với Zipf 0,99, key nóng nhất dồn về một shard. Đây là giới hạn đã chấp nhận ở `design.md` mục 5; H7 đo xem nó đắt tới đâu. H7 `TRƯỢT` không phải là bug và không chặn việc đóng chặng; người ghi quyết định vào báo cáo đóng chặng.
- **Cám dỗ thêm trạng thái dùng chung** (bộ đếm toàn cục, bộ cấp phát chung). Mọi thứ như vậy cần `D-n`.
