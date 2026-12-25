# Chặng 9: Chiến dịch đo

Trạng thái spec: NHÁP. Khi mở chặng, agent viết thêm "Chạm file" và "Hợp đồng" cho từng việc, và kiểm lại cách cài, phiên bản và tham số của từng hệ so sánh với tài liệu chính thức của hệ đó tại thời điểm ấy.

## Mục tiêu

Một báo cáo trả lời bằng số: kho này hơn và thua các hệ có sẵn ở đâu. Hai giả thuyết còn lại (H5, H6) được đo, và sáu giả thuyết trước được đo lại trong cùng điều kiện.

## Phạm vi

- Làm: bộ tải chuẩn, kỷ luật đo, sổ tay chạy từng hệ so sánh, chạy đo, viết báo cáo.
- Không làm: tối ưu hiệu năng để "đẹp số". Mọi thay đổi code trong chặng này phải là sửa bug hoặc thêm công cụ đo. Muốn tối ưu thì mở một chặng mới bằng `D-n`.

Máy: bắt buộc Linux chạy trực tiếp trên máy, có một ổ hoặc một phân vùng SSD dành riêng (`roadmap.md` mục 4).

Thứ mới của chặng này trong bố cục repo (`architecture.md` mục 3): `emberkv-bench` phụ thuộc thêm `emberkv-uring`, `emberkv-core`, `emberkv-buf`, cho chế độ nhúng và cho `fsync-floor`; script `scripts/bench-env.sh`; thư mục `docs/bench/`.

## Việc

### T-9.1 Bộ tải chuẩn

- **Mục tiêu:** `emberkv-bench` phát được các tải mà những hệ khác cũng phát được.
- **Đọc trước:** `design.md` mục 1, 6; `architecture.md` mục 3 (phụ thuộc của `emberkv-bench`).
- **Chạm file:** `crates/emberkv-bench/Cargo.toml`, `crates/emberkv-bench/src/lib.rs`, và các module mới `crates/emberkv-bench/src/workload.rs`, `crates/emberkv-bench/src/embedded.rs`, `crates/emberkv-bench/src/report.rs`. Không sửa `hist.rs`, `main.rs` và `scripts/bench.sh`.
- **Hợp đồng:**
  - `Cargo.toml` thêm ba phụ thuộc workspace theo `architecture.md` mục 3: `emberkv-uring`, `emberkv-core`, `emberkv-buf` (không thêm thư viện ngoài, luật R5). `emberkv-bench` dùng `#![forbid(unsafe_code)]`; `emberkv-buf` được giữ bằng `use emberkv_buf as _;` cho tới T-9.4 (`fsync-floor`).
  - Giao diện công khai của `lib.rs` giữ nguyên: `EXIT_USAGE`, `EXIT_FAILURE`, `USAGE`, `BenchError`, `run(args: &[String], out: &mut dyn Write) -> Result<(), BenchError>`. Các lệnh con hiện có (`fill`, `stats`, `mix`) và các dòng xuất ra `stdout` của chúng giữ nguyên định dạng (`scripts/bench.sh` đọc chúng): `fill` in `filled=<n>`, `stats` in nguyên văn `STATS` của shard 0, `mix` (và `ycsb`) in bốn dòng `ops_per_s=`, `p50_us=`, `p99_us=`, `p999_us=`.
  - **Cấu trúc để mở rộng về sau:** tách module `workload` (YCSB, `TtlDist`, `Rng`, `Zipf`, `key_for`, `value_for`), `embedded` (chạy `Shard` trong tiến trình), `report` (chụp `STATS` mọi shard và ghi file văn bản kết quả), và `lib` (phân tích dòng lệnh, `Backend`, vòng chạy công nhân). Việc này không cài `trace` / `--speed` (T-5.6) và không cài `--threads` / thông lượng theo từng shard (T-8.5), nhưng giữ chỗ cho chúng trong `run` và `WorkerResult`.
  - **Module `workload`:**
    - `Workload`: `A` (50% GET, 50% PUT ghi đè trên `0..keys`, Zipf), `B` (95% GET, 5% PUT ghi đè trên `0..keys`, Zipf), `C` (100% GET trên `0..keys`, Zipf), `D` (95% GET phân bố mới nhất `total - 1 - zipf.sample()`, 5% PUT chèn key mới với bộ đếm `next_key` bắt đầu từ `keys`), `F` (50% GET, 50% đọc-rồi-ghi: một GET rồi một PUT trên cùng key từ phía client, Zipf). Không phân biệt hoa thường. `E`/`e` bị từ chối với `BenchError::Usage` nêu rõ kho không hỗ trợ quét dải.
    - `TtlDist`: `None` (`0` hoặc `none`), `Fixed(u32)` (`<s>`, `0` thành `None`), `Uniform { min, max }` (`<min>..<max>`, yêu cầu `min <= max`), `Weighted { entries, total_weight }` (`<t1>:<w1>,<t2>:<w2>,...`, không rỗng, mỗi trọng số `> 0`, tổng không tràn `u64`). Cài `Display` để ghi lại đúng chuỗi cấu hình vào file kết quả.
    - `Zipf::new(n, theta)` và `Zipf::sample(&mut Rng) -> u64`: `theta == 0.0` chọn đều; `theta > 0.0` dùng xác suất tỷ lệ `1 / (rank + 1)^theta`, tính tổng trọng số ngược từ `n - 1` về `0` rồi chuẩn hoá tích luỹ để giữ độ chính xác dấu phẩy động. Rank 0 nóng nhất. Với `n = 1 000 000` và `theta = 0,99`, 10% rank đầu nhận khoảng 83% (nằm trong 80% đến 90%).
    - `key_for` và `value_for` giữ nguyên như code hiện có của `lib.rs` để `fill` và `mix`/`ycsb` dùng chung tên key và giá trị. Với tải D, khi chèn key mới vượt số chữ số của `--key-size` thì trả `BenchError::Failed` thay vì cắt chữ số gây trùng key.
  - **Lệnh con `mix` (tương thích ngược) và `ycsb` (mới):**
    - `mix` giữ nguyên mọi cờ bắt buộc và mặc định cũ (`--class` mặc định `cache`, `--key-size` và `--value-size` mặc định 16), thêm các cờ tuỳ chọn: `--durable-pct <0..100>`, `--ttl <spec>`, `--mode closed|open`, `--rate <ops/s>`, `--seed <u64>`, `--out <path>`, và nhóm cờ nhúng `--embedded`, `--ram-gb <gib>`, `--shards <n>`, `--max-keys <n>`, `--hash-seed <u64>`, `--ram-only`, `--dir <path>`, `--no-prefill`.
    - `ycsb` nhận `--workload <a|b|c|d|f>`, `--keys <n>`, `--seconds <s>`, `--conns <c>`, tuỳ chọn `--zipf <theta, mặc định 0.99>` và cùng các cờ còn lại như `mix` (không có `--get-pct`).
    - Cờ `--durable-pct` và `--class` không được truyền cùng lúc (lỗi `Usage`). Khi không truyền cả hai, `durable_pct = 0` (chỉ nhóm cache); `--class durable` tương đương `durable_pct = 100`. Khi `durable_pct` nằm trong `1..=99`, mỗi thao tác chọn `Class::Durable` nếu `rng.below(100) < durable_pct`, ngược lại `Class::Cache`. Mọi PUT gửi `ttl_s = ttl.sample(&mut rng)`.
    - **Chế độ điều khiển (`Mode`):** mặc định `closed` (mỗi kết nối gửi lệnh liên tiếp, đo `done - send`). Khi có `--mode open` hoặc có `--rate`: yêu cầu `--rate > 0` hữu hạn; `--mode closed` kèm `--rate` là lỗi `Usage`. Với vòng mở, công nhân `n` (trong `0..conns`) có mốc gửi lệnh thứ `k` là `scheduled = begin + (n + k * conns) / rate`; chờ tới `scheduled` nếu còn sớm (nếu trễ thì gửi ngay để bắt kịp), dừng khi `scheduled >= begin + duration` (trừ trường hợp chưa có lệnh nào ở công nhân 0), và ghi độ trễ `done.saturating_duration_since(scheduled)` (tính từ thời điểm định gửi, không bỏ qua độ trễ xếp hàng).
  - **Chế độ nhúng (`embedded`):**
    - Khi truyền `--embedded`: không nhận `--host` và `--port` (lỗi `Usage`). Không tạo socket TCP.
    - Mỗi shard (`0..shards`, mặc định `shards = 1`) là một `emberkv_core::shard::Shard` thật chạy trên luồng riêng của nó, dùng đồng hồ `emberkv_uring::sys::now()`, không có khoá dùng chung trên `Shard` và không có đường tắt trong lõi. Khoá của mỗi lệnh được định tuyến bằng `emberkv_hash::KeyHash::shard(nshards)`. Khi có `Action::WakeAt`, luồng shard dùng `recv_timeout` để gọi `Shard::tick`. Khi dừng, gửi `Event::Shutdown` và chờ `Action::Stopped`.
    - Bản `--ram-only` (mặc định khi không có `--dir`): kiểm `ram_segs_per_shard = floor(ram_gb * GiB / shards / SEG_SIZE) >= RAM_SEGS_MIN` (`ram_gb` mặc định `0.0625 * shards`), `max_keys` mặc định bằng `keys`; từ chối `--class durable` hoặc `--durable-pct > 0` với `BenchError::Usage` vì lõi `--ram-only` chỉ hỗ trợ nhóm cache. Trừ khi có `--no-prefill`, nạp sẵn `0..keys` trước khi chụp `STATS` đầu và bắt đầu đo.
    - Nhánh `--embedded --dir <path>` hiện trả `BenchError::Failed` nêu rõ cần phần I/O file của `emberkv-uring` (T-4.5) và đọc nguội của lõi (T-4.1 đến T-4.4) trước khi dùng được kho có file. Không giả lập `O_DIRECT` bằng `std::fs`.
  - **File kết quả (`report`, cờ `--out <path>`):**
    - Trước khi chạy đo, chụp toàn bộ `STATS` của mọi shard đang có (qua `Client::stats(0), Client::stats(1), ...` tới khi gặp `InvalidInput` ở TCP, hoặc `Shard::stats().render()` ở chế độ nhúng); sau khi chạy đo xong, chụp lại lần nữa.
    - Ghi ra file văn bản gồm bốn nhóm mục theo thứ tự: `[params]` (mọi tham số của lần chạy), `[result]` (`ops`, `requests`, `elapsed_s`, `ops_per_s`, `p50_us`, `p99_us`, `p999_us`), `[stats_before:shard=<i>]` và `[stats_after:shard=<i>]` cho từng shard.
    - Đối với YCSB F, một phép đọc-rồi-ghi được tính là 1 thao tác logic (`ops`) và 2 yêu cầu (`requests`), độ trễ đo từ lúc bắt đầu/định gửi GET tới khi xong PUT.
    - Khi có `--out`, vẫn in đủ bốn dòng kết quả ra `stdout`. Lỗi tạo hoặc ghi file kết quả trả `BenchError::Failed`.
- **Nghiệm thu:**
  1. Năm tải theo định nghĩa của YCSB: A (50% đọc, 50% ghi đè), B (95% đọc), C (chỉ đọc), D (đọc bản mới nhất), F (đọc rồi ghi lại). Tải F làm bằng một GET rồi một PUT từ client. Không có tải E vì kho không quét dải.
  2. Tải trộn hai nhóm: tỷ lệ key bền và key cache, tỷ lệ đọc ghi, phân bố TTL đều là tham số.
  3. Hai chế độ điều khiển: vòng kín (số kết nối cố định) và vòng mở (tốc độ đến cố định, độ trễ tính từ thời điểm định gửi).
  4. Một chế độ nhúng: chạy các shard ngay trong tiến trình máy phát, không qua TCP, để so với các thư viện nhúng. Chế độ này dùng nguyên `emberkv-uring` và `emberkv-core`, không có đường tắt nào trong lõi. Từ việc này `emberkv-bench` phụ thuộc thêm `emberkv-uring`, `emberkv-core`, `emberkv-buf`.
  5. Kết quả mỗi lần chạy ghi ra một file văn bản gồm: tham số, thông lượng, p50, p99, p99,9, và toàn bộ `STATS` trước và sau.
  6. Phân bố Zipf được kiểm: với 1 triệu key và θ = 0,99, 10% key đứng đầu nhận khoảng 80% đến 90% số lượt truy cập.
- **Bất biến liên quan:** không có.
- **Review:** không cần.

### T-9.2 Kỷ luật đo

- **Mục tiêu:** Mọi con số trong báo cáo tái lập được và so sánh được.
- **Đọc trước:** `process/PROCESS.md` mục 3.
- **Nghiệm thu:**
  1. `scripts/bench-env.sh` ghi lại: CPU, số lõi, RAM, kernel, model và firmware của SSD, hệ file, bộ điều tốc CPU, phiên bản của mọi hệ được đo, mã commit.
  2. Giới hạn RAM cho mọi hệ bằng cùng một cách (cgroup v2), cùng một con số. Bộ đệm trang của kernel được tính vào giới hạn đó.
  3. Trước mỗi lần đo: xoá sạch ổ (`blkdiscard` hoặc tạo lại hệ file), nạp dữ liệu, rồi chạy làm nóng cho tới khi thông lượng ổn định trong 3 cửa sổ liên tiếp. Chỉ đo sau đó.
  4. Byte ghi xuống ổ lấy từ bộ đếm của thiết bị (`/sys/block/<ổ>/stat`), không lấy từ bộ đếm của chính hệ đang đo.
  5. Mỗi cấu hình chạy ít nhất 3 lần; báo cáo trung vị và khoảng.
  6. Mọi tham số không mặc định của mọi hệ được ghi trong sổ tay, kèm lý do.
- **Bất biến liên quan:** không có.
- **Review:** bắt buộc (người khác đọc phải chạy lại được).

### T-9.3 Sổ tay chạy các hệ so sánh

- **Mục tiêu:** Mỗi hệ so sánh có một file hướng dẫn cài, cấu hình và chạy tải tương đương.
- **Đọc trước:** `design.md` mục 8.
- **Nghiệm thu:**
  1. `docs/bench/<hệ>.md` cho từng hệ: RocksDB (bắt buộc, cho H5), một kho log lai của Microsoft (FASTER hoặc Garnet), CacheLib với Navy (cho phần cache), và Valkey hoặc Redis làm mốc thuần RAM. Dragonfly có SSD tiering và Aerospike là tuỳ chọn.
  2. Mỗi file nêu: phiên bản, cách cài, cấu hình, công cụ phát tải được dùng, và những điểm tải không tương đương với tải của kho này.
  3. Các hệ nhúng được so với chế độ nhúng của `emberkv-bench`. Các hệ có server được so qua mạng trên cùng máy.
  4. Cấu hình độ bền được làm ngang nhau khi so nhóm bền: mỗi lệnh ghi chỉ được xác nhận sau fsync, có gộp lô. Hệ nào không làm được điều đó thì ghi rõ và chỉ so ở phần cache.
  5. Các hệ so sánh được cài bên ngoài repo. Không thêm thư viện nào của chúng vào workspace (luật R5).
- **Bất biến liên quan:** không có.
- **Review:** không cần.
- **Phụ thuộc:** T-9.2.

### T-9.4 Đo H6

- **Mục tiêu:** So độ trễ ghi bền với giới hạn vật lý của ổ.
- **Đọc trước:** `architecture.md` mục 3 (ranh giới `unsafe`, module `emberkv_uring::sys`), 10.
- **Nghiệm thu:**
  1. `emberkv-bench fsync-floor`: ghi 4 KiB bằng `O_DIRECT` rồi `fdatasync`, lặp 100 000 lần trên cùng ổ, in p50, p99, p99,9. Chạy hai lần: trên vùng đã được ghi trước đó, và trên vùng vừa cấp chỗ bằng `fallocate` mà chưa ghi. D0 ghi vào vùng loại thứ hai, nên H6 so với số của lần thứ hai; báo cáo nêu cả hai. Lệnh con này dùng bộ đệm căn lề của `emberkv-buf` và các hàm an toàn của `emberkv_uring::sys`; `emberkv-bench` không gọi `libc` và không có `unsafe`.
  2. Đo p99 của PUT bền ở ba mức tải: 1 kết nối, 64 kết nối, và mức tải bằng nửa thông lượng tối đa (vòng mở).
  3. H6 lấy ở mức tải thứ ba: p99 của PUT bền chia p99 của phép đo ở nghiệm thu 1.
  4. Báo cáo ghi ổ có bảo vệ mất điện hay không, vì điều đó đổi con số fsync hàng chục lần.
- **Bất biến liên quan:** không có.
- **Review:** không cần.
- **Phụ thuộc:** T-9.2.

### T-9.5 Chạy và viết báo cáo

- **Mục tiêu:** Báo cáo cuối của dự án.
- **Đọc trước:** `design.md` toàn bộ; mọi `docs/reports/stage-*-close.md`.
- **Nghiệm thu:**
  1. H5: dữ liệu bền gấp 10 lần RAM, tải YCSB A, B, C với Zipf 0,99, so thông lượng và p99 với RocksDB ở cùng giới hạn RAM và cùng mức bền. H5 đạt khi trung bình nhân của tỷ số thông lượng (kho này chia RocksDB) trên ba tải A, B, C không nhỏ hơn 3; từng tải được báo cáo riêng.
  2. Phần cache: phát lại trace của chặng 5 trên kho này và trên CacheLib; so tỷ lệ trúng, byte ghi xuống ổ, RAM dùng.
  3. Phần trộn: cùng một tải trộn hai nhóm chạy trên kho này, và trên cặp "Valkey làm cache cộng RocksDB làm kho bền" với tổng RAM bằng nhau.
  4. Đo lại H1, H2, H3, H4, H7, H8 trên máy này và ghi cạnh số của các chặng trước.
  5. `docs/reports/final.md` có năm phần: bảng tám giả thuyết với ngưỡng, số đo được và kết quả (`ĐẠT`, `TRƯỢT` hoặc `CHƯA KẾT LUẬN`); với mỗi giả thuyết không `ĐẠT`, một đoạn giải thích nguyên nhân dựa trên bộ đếm; một mục "Kho này thua ở đâu" viết thẳng; cấu hình máy; cách chạy lại.
  6. Mọi con số trong báo cáo truy được về một file kết quả trong `docs/reports/raw/`.
  7. Một agent ở phiên mới soát báo cáo bằng prompt P10 (`process/PROMPTS.md`): mỗi câu kết luận phải có số đứng sau, số đó truy được về một file trong `docs/reports/raw/`, và không có câu nào mạnh hơn số của nó. Câu nào phiên soát nêu là không đạt thì được sửa, rồi báo cáo được soát lại cho tới khi không còn nhận xét.
- **Bất biến liên quan:** không có.
- **Review:** bắt buộc.
- **Phụ thuộc:** T-9.1, T-9.3, T-9.4.

## Cổng chặng

- `scripts/check.sh` in `CHECK OK`.
- `scripts/sim.sh full` qua với các dòng dưới.
- sim-full: 200000 all
- Phép đo H5 đã chạy và có trong báo cáo đóng chặng (ngưỡng: trung bình nhân của tỷ số thông lượng trên ba tải A, B, C không nhỏ hơn 3).
- Phép đo H6 đã chạy và có trong báo cáo đóng chặng (ngưỡng: không quá 2 lần).
- `docs/reports/final.md` có đủ năm phần ở nghiệm thu 5 của T-9.5 và đã qua bước soát ở nghiệm thu 7.
- Review T-9.2, T-9.5 đạt.

## Rủi ro và điều cần người quyết

- **So sánh không công bằng.** Mỗi hệ có công cụ đo và mặc định riêng. Chỗ nào không làm ngang được thì nói ra trong báo cáo thay vì chọn cấu hình có lợi cho mình.
- **Giả thuyết `TRƯỢT` là kết quả hợp lệ.** Dự án không thất bại khi H5 hay H6 `TRƯỢT`; nó thất bại khi báo cáo che điều đó. `TRƯỢT` và `CHƯA KẾT LUẬN` không chặn việc đóng chặng. Không đổi ngưỡng sau khi đã thấy số.
- **Ổ phổ thông.** Ổ không có bảo vệ mất điện có fsync chậm; H6 đo tỷ số nên vẫn có nghĩa, nhưng thông lượng ghi bền tuyệt đối sẽ thấp. Báo cáo phải nói rõ loại ổ.
- **Tên và phiên bản các hệ so sánh thay đổi theo thời gian.** Danh sách ở T-9.3 là đề xuất lúc viết gói; người chốt lại lúc mở chặng.
