# Thiết kế tổng thể

File này trả lời "xây cái gì và vì sao". Chi tiết tới từng byte nằm ở `architecture.md` và `formats.md`. Khi hai nơi mâu thuẫn, tài liệu chi tiết thắng và phải có một `D-n` ghi lại.

## 1. Bài toán

Một kho key-value chạy trên một máy, trải trên RAM và SSD. RAM lọc dữ liệu mới và giữ phần nóng. SSD giữ phần còn lại dưới dạng log chia segment.

| Giả định về tải | Giá trị |
|---|---|
| Thao tác | GET, PUT, DELETE, có TTL |
| Key | 1 đến 255 byte, thường 16 đến 64 byte |
| Value | 0 đến 8192 byte, thường 100 byte đến 4 KB |
| Phân bố truy cập | Lệch (Zipf), một phần nhỏ key nhận phần lớn lượt đọc |
| Cỡ dữ liệu | Khoảng 10 lần RAM, ví dụ 8 GB RAM và 80 GB SSD |
| Máy | Linux x86-64, 4 đến 16 lõi, SSD NVMe |

Ngoài phạm vi: quét theo dải key, nhiều máy, giao dịch nhiều key, hàng tỷ bản ghi dưới 64 byte.

## 2. Hai nhóm key

Client chọn nhóm trong từng lệnh. Cùng một chuỗi key ở hai nhóm là hai key khác nhau.

| | Nhóm cache | Nhóm bền |
|---|---|---|
| Ví dụ | Bản sao dữ liệu từ database, kết quả tính sẵn | Session, khoá idempotency, bộ đếm |
| Ghi được xác nhận khi | Đã vào RAM | Đã được fsync xuống SSD |
| Khi RAM đầy | Xuống SSD nếu đáng, không thì bị bỏ | Chỉ bỏ bản trong RAM |
| Khi SSD đầy | Bỏ segment cũ nhất | Trả lỗi hết chỗ |
| Sau crash | Mất toàn bộ | Không mất gì đã xác nhận |
| Sau tắt êm | Giữ phần đã nằm trên SSD | Giữ nguyên |

Cả hai nhóm đều dùng được TTL. Bản ghi bền hết hạn được coi như đã xoá.

## 3. Kiến trúc

```
client ──băm key──▶ chọn shard ──▶ một kết nối tới shard đó

┌──────────────────────────── một shard = một luồng ────────────────────────────┐
│ RAM                                                                           │
│   chỉ mục băm      vùng mới            vùng nóng           đuôi log D0        │
│   (ô 8 byte,       (bản ghi cache      (bản ghi hay đọc,   (bộ đệm của        │
│    không giữ key)   vừa ghi, FIFO)      FIFO có ở lại)      segment D0 đang mở)│
│        │                │                    ▲                   │            │
│        │ checkpoint     │ được đọc lại       │ đọc lần hai       │ mỗi commit │
│        ▼                ▼                    │                   ▼            │
│ SSD (một file cấp sẵn, chia segment 1 MiB)                                    │
│   checkpoint       dòng cache C0..C7   ──────┘            dòng bền D0→D1→D2   │
│   chỉ mục          theo lớp TTL                           D0 là log ghi trước │
└───────────────────────────────────────────────────────────────────────────────┘
```

Năm quyết định định hình thiết kế:

| Quyết định | Chọn | Cái giá |
|---|---|---|
| Luồng | Mỗi lõi một shard, không dùng chung gì; client băm key để chọn shard | Thua khi tải dồn vào một shard |
| Chỉ mục | Bảng băm trong RAM, ô 8 byte, không giữ key | Phải đọc bản ghi mới chắc đúng key |
| Bố cục SSD | Log chia segment, nhiều dòng ghi tách theo nhóm và tuổi thọ | Phải chừa 25% SSD cho việc dọn |
| Đường đi dữ liệu | Cache vào RAM trước, chỉ xuống SSD khi được đọc lại. Bền ghi thẳng vào log, một lần | Crash thì nhóm cache về rỗng |
| I/O và độ bền | io_uring với O_DIRECT; mỗi shard tự commit log của mình | fsync trên ổ phổ thông chậm |

## 4. Ba chỗ hai nhóm key cộng hưởng

1. **Ghi không cần đọc trước.** Ghi đè một key cache nguội không phải đọc SSD để so key, vì nhóm cache được phép mất.
2. **Thu hồi không cần chép.** Chỗ của nhóm cache được trả bằng cách bỏ nguyên segment. Bộ dọn chỉ tốn công cho nhóm bền.
3. **RAM chảy về nơi đang nóng.** Bản sao nóng của nhóm bền và bản ghi cache dùng chung vùng nóng.

## 5. Giới hạn đã chấp nhận

- "Bền" là bền trên một ổ SSD của một máy. Không nhân bản sang máy khác.
- Sau crash, nhóm cache về rỗng.
- Ghi đè hoặc xoá một key bền nguội tốn một lần đọc SSD để so key.
- Một shard nóng không mượn được CPU của shard khác.
- Không quét dải. Bản ghi trung bình dưới khoảng 300 byte làm chỉ mục chiếm quá nhiều RAM.
- Không có thao tác nguyên tử trên nhiều key.
- Dữ liệu bền còn sống nên giữ dưới 75% SSD. Trên mức đó bộ dọn chép ngày càng nhiều, và từ khoảng 80% PUT bền có thể nhận `ERR_FULL` từng đợt.
- Không chống client ác ý cố tình dựng byte trong value để giả một bản ghi log sau một lần ghi rách.

## 6. Giả thuyết phải đo

Thiết kế đứng hay đổ ở tám giả thuyết này. Ngưỡng là mức đề xuất ban đầu.

| ID | Giả thuyết | Ngưỡng | Đo ở chặng |
|---|---|---|---|
| H1 | RAM của chỉ mục cho mỗi key, khi kho chứa đủ `max_keys` key | ≤ 13 byte | 2 |
| H2 | Byte ghi SSD chia byte client ghi, nhóm cache | ≤ 0,6 | 5 |
| H3 | Phần chỗ của nhóm cache thu về nhờ hết hạn, không phải chép | ≥ 70% | 5 |
| H4 | Hệ số khuếch đại ghi của nhóm bền khi SSD đầy 75% | ≤ 2 | 7 |
| H5 | Thông lượng khi dữ liệu gấp 10 lần RAM, so với RocksDB | ≥ 3 lần | 9 |
| H6 | Độ trễ p99 của PUT bền so với fsync trần của ổ | ≤ 2 lần | 9 |
| H7 | Thông lượng ở Zipf 0,99 so với tải đều, 8 shard | ≥ 80% | 8 |
| H8 | Thời gian khôi phục sau crash với 80 GB | ≤ 10 giây | 6 |

Cách tính H1 đến H4, theo tên bộ đếm ở `architecture.md` mục 19:

- H1 = `index_bytes / index_used_slots`.
- H2 = `ssd_bytes_c / client_bytes_cache`.
- H3 = `cseg_freed_expired / (cseg_freed_expired + cseg_freed_evicted)`.
- H4 = `(ssd_bytes_d0 + ssd_bytes_d1 + ssd_bytes_d2 + ssd_bytes_ckpt) / client_bytes_durable`, tính trên hiệu số bộ đếm của giai đoạn đo.

H5 đạt khi trung bình nhân của tỷ số thông lượng trên ba tải A, B, C không nhỏ hơn 3; từng tải được báo cáo riêng. H8 so trung vị của các lần đo với ngưỡng.

## 7. Điều chỉnh so với bản thiết kế gốc

Bản thiết kế gốc (viết trước gói này) khác ở chín chỗ. Lý do đầy đủ ở `decisions.md`. Bản thiết kế gốc không nằm trong gói và không cần để làm việc.

| Bản gốc | Bản này | Quyết định |
|---|---|---|
| Chỉ mục lớn dần bằng cách tách trang | Bảng cỡ cố định, có bucket tràn | D-9 |
| Chỉ mục tốn khoảng 12 byte mỗi key | Khoảng 13 byte, vì băm ngẫu nhiên làm một phần bucket phải có bucket tràn | D-9 |
| Vùng mới trong RAM chia theo lớp TTL | RAM không chia lớp TTL ở bản đầu; SSD vẫn chia | D-10 |
| Bộ dọn (chặng 6) trước checkpoint (chặng 7) | Checkpoint trước, bộ dọn sau | D-11 |
| Checkpoint chỉ ghi trang đã đổi | Bản đầu ghi toàn bộ chỉ mục mỗi lần | D-12 |
| Khi chạy lại log, bản ghi được nhận nhờ CRC và LSN nối tiếp | Mỗi bản ghi mang thêm số epoch của lần chạy, để loại bản ghi còn sót sau đuôi log | D-16 |
| Một phần dự trữ chung cho các dòng bền | Bốn mức dự trữ xếp chồng: checkpoint, bộ dọn, DELETE bền, PUT bền | D-17 |
| Việc nền không bị ràng buộc bởi thao tác đang chờ I/O | Việc nền bỏ qua bản ghi có khoá theo key đang bị giữ | D-18 |
| Checkpoint chép chỉ mục theo từng trang | Mỗi trang chính được chép cùng toàn bộ ô tràn của nó trong một bước | D-19 |

## 8. Nguồn

Thiết kế ghép ý từ các hệ và bài báo sau.

| Ý | Lấy từ |
|---|---|
| Ô chỉ mục 8 byte không giữ key, bucket 64 byte | FASTER (SIGMOD 2018) |
| Tách log nóng và nguội, bản sao nóng, dọn bằng tra chỉ mục | F2 (2023) |
| Segment theo TTL, hết hạn bỏ nguyên khối | Segcache (NSDI 2021), BigKV (EuroSys 2023) |
| Chỉ ghi xuống flash thứ được đọc lại | S3-FIFO (SOSP 2023), Flashield |
| Quy tắc sống chết và chọn segment để dọn | RAMCloud (FAST 2014) |
| Tách dữ liệu theo tuổi thọ | SepBIT (FAST 2022) |
| Log bền chính là nơi ở của dữ liệu | Tidehunter (2026) |
| Mỗi worker tự commit | Autonomous commit (SIGMOD 2025) |
| Mỗi lõi một worker tự làm I/O, O_DIRECT | Haas và Leis (VLDB 2023), KVell (SOSP 2019) |
| Kiểm thử bằng mô phỏng tất định | TigerBeetle |
