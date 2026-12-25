# Định dạng dữ liệu

Mọi số nhiều byte đều little-endian. Mọi độ dài tính bằng byte. Đổi bất cứ điều gì trong file này cần một `D-n`.

## 1. Hằng số

Mỗi hằng số khai báo đúng một lần. Phần lớn ở `crates/emberkv-core/src/consts.rs`. Hai ngoại lệ do hướng phụ thuộc: `ALIGN` ở `emberkv-buf` (lõi định nghĩa `BLOCK` bằng nó), và `KEY_MIN`, `KEY_MAX`, `VAL_MAX` ở `emberkv-hash` (lõi xuất lại). Không viết lại con số ở nơi nào khác. Hằng của giao thức mạng nằm ở `protocol.md` mục 1 và khai báo ở `emberkv-proto`.

| Tên | Giá trị | Ý nghĩa |
|---|---|---|
| `ALIGN` | 4096 | Căn lề của bộ đệm I/O. Khai báo ở `emberkv-buf` |
| `BLOCK` | 4096 | Đơn vị đọc ghi SSD. Bằng `ALIGN` |
| `SEG_SIZE` | 1 048 576 | Cỡ một segment (1 MiB) |
| `SEG_HDR` | 64 | Cỡ phần đầu segment |
| `REC_HDR` | 32 | Cỡ phần đầu bản ghi |
| `REC_ALIGN` | 8 | Bản ghi bắt đầu và kết thúc ở bội của 8 |
| `KEY_MIN`, `KEY_MAX` | 1, 255 | Độ dài key. Khai báo ở `emberkv-hash` |
| `VAL_MAX` | 8192 | Độ dài value lớn nhất. Khai báo ở `emberkv-hash` |
| `SEG_ID_BITS` | 23 | Số bit của mã segment |
| `OFF_BITS` | 17 | Số bit của vị trí trong segment, đơn vị 8 byte |
| `RAM_SEG_BASE` | 4 194 304 (2^22) | Mã segment từ đây trở lên chỉ nằm trong RAM |
| `MAX_SSD_SEGS` | 4 194 304 (2^22) | Số segment SSD tối đa của một shard. `format` từ chối `ssd_segs` lớn hơn |
| `SLOTS_PER_BUCKET` | 7 | Số ô dữ liệu trong một bucket |
| `BUCKET_SIZE` | 64 | Cỡ một bucket |
| `BUCKETS_PER_PAGE` | 64 | Số bucket trong một trang chỉ mục 4096 byte |
| `FREQ_MAX` | 3 | Giá trị lớn nhất của bộ đếm đọc |
| `SB_SIZE` | 4096 | Cỡ một superblock |
| `SEG_BASE` | 1 048 576 | Offset trong file của segment số 0 |
| `MIN_SSD_TTL` | 600 | Hạn còn lại tối thiểu (giây) để bản ghi cache được xuống SSD |
| `NEW_AREA_PCT` | 10 | Phần trăm segment RAM dành cho vùng mới |
| `GHOST_SLOTS` | 1 048 576 | Số ô của bộ lọc "vừa bị bỏ" |
| `CKPT_D0_BYTES` | 2 147 483 648 | Lượng D0 ghi thêm thì tới hạn checkpoint |
| `CKPT_MAX_INTERVAL_S` | 600 | Khoảng cách tối đa giữa hai checkpoint khi D0 có thay đổi |
| `REINSERT_MAX_PCT` | 25 | Phần tối đa của một segment cache được giữ lại khi bị đẩy |
| `TICK_BUDGET` | 256 | Số bản ghi tối đa mỗi việc nền xử lý trong một tick |
| `RAM_SEGS_MIN` | 8 | `ram_segs` nhỏ nhất của shard thuần RAM |
| `RAM_SEGS_MIN_SSD` | 32 | `ram_segs` nhỏ nhất của shard có SSD |
| `RAM_FREE_MIN` | 4 | Số segment RAM rỗi mà dưới mức đó việc đẩy khỏi RAM chạy |
| `REPLAY_READS_MAX` | 256 | Số lần đọc xác minh đồng thời tối đa khi chạy lại D0 |
| `CKPT_PAGES_PER_TICK` | 64 | Số trang chỉ mục checkpoint chép tối đa mỗi tick |
| `CKPT_OVF_SLOTS_MAX` | 8192 | Số ô tràn tối đa trong một mục checkpoint loại 2 |
| `CKPT_SEGTAB_MAX` | 1024 | Số segment tối đa trong một mục checkpoint loại 3 |
| `RESERVE_CLEAN_SEGS` | 4 | Phần dự trữ cho D1, D2 trên mức của checkpoint |
| `RESERVE_DELETE_SEGS` | 2 | Phần dự trữ cho bản ghi xoá trên mức của bộ dọn |
| `RESERVE_PUT_SEGS` | 2 | Khoảng cách giữa ngưỡng nhận DELETE bền và ngưỡng nhận PUT bền |
| `LOW_WATER_MIN_SEGS` | 16 | Phần cố định của `LOW_WATER` |
| `LOW_WATER_PCT` | 6 | Phần theo tỷ lệ của `LOW_WATER` (phần trăm số segment SSD, làm tròn xuống) |
| `LOW_WATER_SLACK` | 8 | Việc đẩy segment cache dừng khi số rỗi vượt `LOW_WATER` cộng số này |
| `CKPT_FREE_DIV` | 4 | Checkpoint vì thiếu chỗ được xét khi số rỗi không lớn hơn `RESERVE_PUT` cộng phần đệm chia số này |
| `CKPT_YIELD_DIV` | 2 | Khi đó, checkpoint chạy nếu số segment `PendingFree` từ phần đệm chia số này trở lên |
| `CKPT_URGENT_DIV` | 4 | Khi số rỗi không lớn hơn `RESERVE_PUT`, checkpoint chạy nếu số segment `PendingFree` từ phần đệm chia số này trở lên |
| `DURABLE_GARBAGE_PCT` | 33 | Tỷ lệ rác của nhóm bền mà trên mức đó bộ dọn chạy khi đang phải đẩy segment cache |
| `CONN_PENDING_MAX` | 1024 | Số request chưa trả lời tối đa của một kết nối |
| `TICK_WAKE_NS` | 1 000 000 | Khoảng hẹn `WakeAt` khi còn việc nền dang dở |
| `NONE_U32` | 0xFFFF_FFFF | "Không có" cho trường u32 |

`LSN`, `seg_seq` và `chain_seq` bắt đầu từ 1. Giá trị 0 nghĩa là "không có".

## 2. Băm và cách dùng từng bit

```
h = XXH64(seed = hash_seed, data = [class_byte] ++ key)
class_byte: 0 = cache, 1 = bền
```

`hash_seed` sinh ngẫu nhiên lúc tạo kho và nằm trong superblock. `store_id` không được suy ra từ `hash_seed` (mục 8.1). Shard thuần RAM không có superblock và lấy `hash_seed` từ dòng lệnh (`architecture.md` mục 17).

| Bit của `h` | Tên | Dùng để |
|---|---|---|
| 63..48 (16 bit) | `hs` | Chọn shard: `shard = (hs * nshards) >> 16` |
| 47..16 (32 bit) | `hm` | Chọn bucket: `bucket = (hm * nbuckets) >> 32` |
| 15..0 (16 bit) | `tag` | Lưu trong ô chỉ mục |

Phép nhân làm trên `u64`. `nbuckets` không cần là luỹ thừa của 2.

## 3. Địa chỉ

Địa chỉ 40 bit gọi tên một vị trí trong một segment.

```
addr = (seg_id << 17) | (offset / 8)
seg_id : 23 bit
offset : byte trong segment, bội của 8, từ 64 đến SEG_SIZE - 8
```

- `addr = 0` nghĩa là "không có". Không bản ghi nào ở offset 0 vì 64 byte đầu là phần đầu segment.
- `seg_id < RAM_SEG_BASE`: segment có chỗ trên SSD, tại offset file `SEG_BASE + seg_id * SEG_SIZE`.
- `seg_id >= RAM_SEG_BASE`: segment chỉ nằm trong RAM.

## 4. Ô chỉ mục (8 byte)

| Bit | Trường | Ý nghĩa |
|---|---|---|
| 0..39 | `addr` | Địa chỉ bản ghi |
| 40..55 | `tag` | 16 bit thấp của băm |
| 56 | `class` | 0 = cache, 1 = bền |
| 57..58 | `freq` | Bộ đếm đọc, bão hoà ở 3 |
| 59..60 | `span` | Số khối 4096 byte mà bản ghi chạm tới, trừ 1 |
| 61..63 | dự trữ | Luôn bằng 0 |

Ô có giá trị 0 là ô rỗng.

`span` tính lúc ghi bằng hàm `span_of(offset, total_len)`: `span = (offset + total_len - 1) / BLOCK - offset / BLOCK`. Với các giới hạn ở mục 1, `span` luôn từ 0 đến 3.

## 5. Bucket (64 byte) và bảng chỉ mục

```
bucket = [u64; 8]
  word 0..6 : bảy ô chỉ mục
  word 7    : meta
      bit 0..31  : (số thứ tự bucket tràn) + 1; 0 nghĩa là không có bucket tràn
      bit 32..63 : dự trữ, bằng 0
```

- **Bảng chính:** mảng `nbuckets` bucket, cấp một lần lúc khởi động, không đổi cỡ. `nbuckets = ceil(max_keys / 7)`, với `max_keys` lấy từ cấu hình. Khi kho chứa đủ `max_keys` key, băm ngẫu nhiên làm khoảng 40% bucket chính có một bucket tràn, và chỉ mục tốn khoảng 12,9 byte cho mỗi key.
- **Vùng tràn:** mảng bucket lớn dần theo từng trang 64 bucket. Bucket tràn nối thành chuỗi qua word 7. Bucket tràn trống hẳn được gỡ khỏi chuỗi và đưa vào danh sách rỗi. Bucket tràn nằm trong danh sách rỗi luôn toàn byte 0, kể cả word 7. Danh sách rỗi được giữ bằng một cấu trúc riêng, không xâu qua word 7.
- **Trang chỉ mục:** 64 bucket liên tiếp, đúng 4096 byte. Trang chỉ có ý nghĩa với checkpoint. Trang `p` của bảng chính gồm bucket `64p` đến `64p + 63`. Bảng chính có `ceil(nbuckets / 64)` trang; trang cuối có thể thiếu bucket.

Thứ tự duyệt khi tra: bucket chính từ ô 0 đến ô 6, rồi từng bucket tràn theo chuỗi.

## 6. Bản ghi

Dùng chung cho mọi segment, trong RAM lẫn trên SSD.

| Offset | Cỡ | Trường | Ý nghĩa |
|---|---|---|---|
| 0 | 4 | `crc` | CRC32C của 8 byte thấp của `store_id` (8 byte đầu của trường 16 byte, tức offset 16 đến 23 của superblock, mục 8.1; đúng 8 byte ở offset 40 của phần đầu segment, mục 7.1), nối tiếp là các byte của bản ghi từ offset 4 đến hết `total_len` |
| 4 | 4 | `total_len` | Tổng độ dài kể cả phần đầu và phần đệm. Bội của 8. Bằng 0 nghĩa là không còn bản ghi trong khối này |
| 8 | 8 | `lsn` | Số thứ tự của shard. Bản ghi cache dùng 0 |
| 16 | 4 | `expire_at` | Giây Unix lúc hết hạn. 0 là không hết hạn |
| 20 | 2 | `key_len` | 1 đến 255 |
| 22 | 1 | `flags` | bit 0: nhóm (1 = bền). bit 1: bản ghi xoá. bit 2: bản sao nóng (chỉ có ở nhóm bền). Các bit khác bằng 0 |
| 23 | 1 | `ver` | Bằng 1 |
| 24 | 4 | `val_len` | 0 đến 8192. Bản ghi xoá dùng 0 |
| 28 | 4 | `epoch` | Epoch của lần chạy đã ghi bản ghi, xem mục 8.1 |
| 32 | 8 | `home` | Chỉ có khi bit 2 của `flags` bật: địa chỉ bản gốc, 40 bit thấp |
| tiếp | `key_len` | key | |
| tiếp | `val_len` | value | |
| tiếp | 0..7 | đệm | Byte 0, cho tới bội của 8 |

`total_len = round_up_8(32 + (8 nếu là bản sao nóng) + key_len + val_len)`.

`epoch` của bản ghi mới là epoch hiện tại của shard, với cả bản ghi bền lẫn bản ghi cache. Bản chép do bộ dọn tạo giữ nguyên `epoch` của bản ghi nguồn.

Bản ghi hợp lệ khi tất cả các điều sau đúng:

1. `total_len` là bội của 8, không nhỏ hơn 40, và `offset + total_len <= SEG_SIZE`.
2. `ver = 1`, các bit dự trữ bằng 0.
3. `key_len` và `val_len` trong giới hạn, và `total_len` khớp công thức.
4. `crc` khớp.

Không điều nào trong bốn điều trên được bỏ qua khi đọc từ SSD.

`store_id` nằm trong `crc` để byte do client gửi không bao giờ qua được phép kiểm (D-24). Value dài tới 8192 byte nên phủ được đầu của một hay hai khối, mà luật chạy lại D0 (mục 7.6) đọc bản ghi ở đầu khối. `store_id` sinh ngẫu nhiên lúc tạo kho và không được gửi cho client dưới bất cứ dạng nào. Luật áp dụng như nhau cho bản ghi trong RAM và trên SSD; kho không có file dùng `store_id` bằng 0.

## 7. Segment

### 7.1 Phần đầu (64 byte)

| Offset | Cỡ | Trường | Ý nghĩa |
|---|---|---|---|
| 0 | 4 | `magic` | Các byte `K`, `S`, `E`, `G` |
| 4 | 2 | `ver` | Bằng 1 |
| 6 | 1 | `stream` | Mã dòng ghi, xem 7.2 |
| 7 | 1 | `flags` | Bằng 0 |
| 8 | 4 | `seg_id` | Mã của chính segment này |
| 12 | 4 | `created_s` | Giây Unix lúc mở |
| 16 | 8 | `seg_seq` | Số thứ tự mở segment của shard, tăng dần qua mọi dòng |
| 24 | 8 | `first_lsn` | LSN đầu tiên, cho D0. Dòng khác dùng 0 |
| 32 | 4 | `next_seg` | Segment kế tiếp trong chuỗi, cho D0 và CKPT. `NONE_U32` nếu không có |
| 36 | 4 | `epoch` | Epoch lúc mở segment |
| 40 | 8 | `store_id` | 8 byte thấp của mã kho |
| 48 | 8 | `chain_seq` | Vị trí trong chuỗi: với D0 tăng 1 qua mỗi segment (segment D0 đầu tiên của kho là 1); với CKPT là 1, 2, 3… trong một checkpoint; dòng khác dùng 0 |
| 56 | 4 | dự trữ | Bằng 0 |
| 60 | 4 | `crc` | CRC32C của byte 0 đến 59 |

Phần đầu hợp lệ khi `magic` và `ver` đúng, `flags` và phần dự trữ bằng 0, `stream` là một mã ở 7.2, và `crc` khớp.

Bản ghi đầu tiên bắt đầu ở offset 64.

### 7.2 Mã dòng ghi

| Mã | Tên | Nằm ở | Chứa |
|---|---|---|---|
| 0 | `D0` | SSD | Mọi lệnh ghi và xoá của nhóm bền, theo thứ tự LSN |
| 1 | `D1` | SSD | Bản ghi bền sống sót từ D0 |
| 2 | `D2` | SSD | Bản ghi bền sống sót từ D1 và D2 |
| 8..15 | `C0`..`C7` | SSD | Bản ghi cache được nhận, theo lớp TTL |
| 16 | `CKPT` | SSD | Checkpoint |
| 32 | `RAM_NEW` | RAM | Bản ghi cache vừa ghi |
| 33 | `RAM_HOT` | RAM | Bản ghi nóng và bản sao nóng |

### 7.3 Lớp TTL của dòng cache

Lớp chọn theo hạn còn lại lúc bản ghi được nhận xuống SSD.

| Dòng | Hạn còn lại (giây) |
|---|---|
| C0 | 600 đến dưới 1 800 |
| C1 | 1 800 đến dưới 7 200 |
| C2 | 7 200 đến dưới 28 800 |
| C3 | 28 800 đến dưới 86 400 |
| C4 | 86 400 đến dưới 345 600 |
| C5 | 345 600 đến dưới 1 382 400 |
| C6 | từ 1 382 400 trở lên |
| C7 | không có hạn |

Hạn còn lại dưới 600 giây thì bản ghi không được xuống SSD.

### 7.4 Quy tắc đọc một segment

Bắt đầu ở offset 64. Lặp:

1. Nếu `offset + 40 > SEG_SIZE`: hết.
2. Đọc `total_len`. `total_len = 0`: đặt vị trí mới là `(offset / BLOCK + 1) × BLOCK`; vượt `SEG_SIZE` thì hết, không thì quay lại bước 1. `total_len` khác 0: sang bước 3.
3. Kiểm bản ghi theo mục 6. Không hợp lệ: hết, và báo vị trí dừng.
4. Hợp lệ: trả bản ghi, cộng `total_len` vào offset.

Phép chia ở bước 2 là chia nguyên, nên vị trí mới luôn là đầu của khối kế tiếp, kể cả khi `offset` đang ở đúng đầu một khối.

Quy tắc này dựa vào byte 0 ở những chỗ chưa ghi: ảnh của một segment được xoá trắng mỗi lần cấp, kể cả khi dùng lại bộ đệm cũ.

Hai trường hợp không dùng quy tắc này. Việc chạy lại D0 lúc khôi phục dùng luật ở mục 7.6. Việc bộ dọn duyệt một segment D0, D1, D2 dùng cách duyệt khoan dung ở `architecture.md` mục 7.4: gặp bản ghi không hợp lệ thì nhảy tới đầu khối kế tiếp và duyệt tiếp tới hết segment, vì vết rách của một lô bị mất nằm lại trong segment D0 vĩnh viễn. Cách duyệt đó còn coi `total_len = 0` mà phần còn lại của khối khác 0 là một vùng không hợp lệ, điều mà bước 2 ở trên bỏ qua.

### 7.5 Chuỗi D0

Khi mở một segment D0, shard đặt trước luôn segment kế tiếp và ghi mã của nó vào `next_seg`. Segment D0 đầu tiên của kho có `chain_seq` bằng 1; mỗi segment kế tiếp trong chuỗi có `chain_seq` lớn hơn segment trước đúng 1.

Phần đầu của mọi segment D0, kể cả segment đầu tiên, xuống đĩa cùng lần commit đầu tiên vào segment đó. Trong một lần chạy nó không bị ghi lại (INV-10). `format` chỉ ghi hai superblock (mục 8.1) và không ghi gì vào vùng segment, nên segment `d0_first_seg` của một kho vừa tạo chưa có phần đầu trên đĩa.

Segment kế tiếp trong chuỗi hợp lệ khi phần đầu của nó hợp lệ (mục 7.1), `stream` là D0, `seg_id` bằng mã của segment đang đọc, `store_id` khớp, và `chain_seq` bằng `chain_seq` của segment trước cộng 1. `seg_seq` không tham gia điều kiện này: nó là bộ đếm chung của mọi dòng, nên hai segment D0 liên tiếp thường không có `seg_seq` liền nhau.

Khôi phục đi theo chuỗi và kết thúc chuỗi theo luật ở mục 7.6.

### 7.6 Luật chạy lại D0

Điểm chạy lại lấy từ mục trạng thái của checkpoint (mục 9.4): segment `replay_seg`, offset `replay_off`, và `chain_seq` mong đợi của segment đó là `replay_chain_seq`. Khi không có checkpoint: điểm chạy lại là offset 64 của `d0_first_seg`, `chain_seq` mong đợi là 1, và `ckpt_lsn` là 0. Segment chứa điểm chạy lại gọi là segment chạy lại.

Trạng thái khi duyệt: LSN mong đợi `want` (LSN được nhận cuối cộng 1; ban đầu là `ckpt_lsn + 1`), và `prev_epoch` (epoch của bản ghi được nhận cuối; ban đầu là `epoch` trong mục trạng thái của checkpoint, hoặc 0).

Một bản ghi tại vị trí `p` **được nhận** khi cả bốn điều đúng: hợp lệ theo mục 6; bit nhóm là bền; `lsn == want`; `epoch >= prev_epoch`. Không có chặn trên cho `epoch`: epoch của lần chạy mới được lấy lớn hơn mọi epoch đã gặp (`architecture.md` mục 13).

Duyệt một segment, bắt đầu ở `p` (offset 64, hoặc `replay_off` với segment chạy lại):

1. Nếu `p + 40 > SEG_SIZE`: hết segment.
2. Bản ghi tại `p` được nhận: áp dụng nó, `p += total_len`, lặp lại.
3. Không được nhận (kể cả `total_len = 0`, sai CRC, sai LSN, sai epoch): nếu `p` không phải bội của `BLOCK` thì đặt `p = round_up(p, BLOCK)` và lặp lại; nếu `p` là bội của `BLOCK` thì hết segment.

Khi hết một segment, vì bất cứ lý do gì, luôn xét `next_seg` của nó: phần đầu phải hợp lệ theo mục 7.5 (CRC, `stream` là D0, `seg_id` đúng bằng mã segment đang đọc, `store_id` khớp, `chain_seq` bằng của segment trước cộng 1) **và** bản ghi tại offset 64 của nó phải được nhận. Thoả cả hai thì duyệt tiếp segment đó từ offset 64. Không thoả thì chuỗi kết thúc.

Segment chạy lại cũng phải có phần đầu qua được các kiểm trên, với `chain_seq` bằng giá trị mong đợi. Không qua thì không bản ghi nào được nhận và chuỗi kết thúc ngay.

Vì sao luật này đúng: mỗi lô commit bắt đầu ở đầu một khối, nên sau một lô bị rách, bản ghi đầu tiên của lần chạy sau luôn nằm đúng ở đầu khối kế tiếp sau bản ghi được nhận cuối. Phần rách còn sót nằm giữa khối và bị nhảy qua. Bản ghi cũ còn sót ở đầu một khối phía sau bị loại nhờ `lsn` hoặc `epoch`. Đầu khối kế tiếp cũng có thể nằm giữa value của một bản ghi rách; byte ở đó do client chọn, và bị loại nhờ `crc` có `store_id` (mục 6).

**Dấu hiệu thiếu dữ liệu bền (D-25).** Một vết rách của lô cuối và một chỗ hỏng giữa log trông giống nhau ở vị trí dừng, nhưng khác nhau ở phần phía sau. Trong cùng một segment, giả sử có hai bản ghi hợp lệ theo mục 6 mà:

- bản ghi thứ nhất có `lsn = L`, `L >= want`, và kết thúc ở giữa một khối;
- bản ghi thứ hai nằm ở đầu khối kế tiếp, có `lsn = L + 1` và cùng `epoch`.

Trong một lô, các bản ghi của cùng segment nằm liền nhau, nên hai bản ghi này thuộc hai lô. Lô sau chỉ được nộp sau `SyncDone` của lô trước (INV-17), nên mọi LSN tới `L` đã bền, và việc chạy lại đang thiếu ít nhất bản ghi `want`. Chỉ riêng một bản ghi có `lsn` cao không chứng minh gì: một lô rách lỗ chỗ để lại đúng những bản ghi như vậy.

Dấu hiệu được tìm ở hai chỗ, trên bộ đệm đã đọc: từ cuối bản ghi được nhận cuối cùng của một segment, mỗi khi duyệt hết segment đó; và từ offset 64 của segment làm chuỗi kết thúc, kể cả khi phần đầu của nó không hợp lệ. Cách tìm: vị trí không có bản ghi hợp lệ thì nhảy tới đầu khối kế tiếp. Thấy dấu hiệu thì chuỗi không được kết thúc ở đó: xử lý theo `architecture.md` mục 13.2.

Sau khi chuỗi kết thúc:

- Đuôi D0 được xác định ở `architecture.md` mục 13.2, với "bản ghi được nhận cuối cùng" hiểu theo luật trên.
- `next_lsn` bằng `want` lúc chuỗi kết thúc. Nếu không bản ghi nào được nhận: `next_lsn = ckpt_lsn + 1` và (từ chặng 6) `install_mark = ckpt_lsn`.
- `next_seg_seq` sau khôi phục là giá trị lớn nhất giữa `next_seg_seq` trong mục trạng thái (hoặc 1) và `seg_seq` lớn nhất gặp trong mọi phần đầu segment đã đọc cộng 1.

## 8. File của một shard

```
offset 0         : superblock A (4096 byte)
offset 4096      : superblock B (4096 byte)
offset 8192      : không dùng, tới 1 048 575
offset SEG_BASE  : segment 0
...              : segment ssd_segs - 1
```

Tên file: `shard-NNN.dat`, với `NNN` là số shard ba chữ số. Lúc tạo kho, file luôn được tạo mới và cấp đủ chỗ (`fallocate`), nên vùng segment của một kho vừa tạo toàn byte 0. File không đổi cỡ.

### 8.1 Superblock

| Offset | Cỡ | Trường | Ý nghĩa |
|---|---|---|---|
| 0 | 8 | `magic` | Các byte `EMBRKVSB` |
| 8 | 4 | `ver` | Bằng 1 |
| 12 | 2 | `shard_id` | |
| 14 | 2 | `nshards` | |
| 16 | 16 | `store_id` | Mã kho, lấy từ nguồn ngẫu nhiên của hệ điều hành lúc tạo, độc lập với `hash_seed` (D-24) |
| 32 | 8 | `hash_seed` | |
| 40 | 4 | `seg_size` | Phải bằng `SEG_SIZE` |
| 44 | 4 | `block` | Phải bằng `BLOCK` |
| 48 | 4 | `ssd_segs` | Số segment trong file. Không lớn hơn `MAX_SSD_SEGS` |
| 52 | 4 | `nbuckets` | Cỡ bảng chỉ mục chính |
| 56 | 8 | `sb_seq` | Số thứ tự của superblock, tăng mỗi lần ghi |
| 64 | 1 | `clean` | 1 nếu lần tắt gần nhất là tắt êm |
| 65 | 7 | dự trữ | Bằng 0 |
| 72 | 4 | `ckpt_first_seg` | Segment đầu của checkpoint mới nhất. `NONE_U32` nếu chưa có |
| 76 | 4 | `d0_first_seg` | Segment D0 đầu tiên của kho |
| 80 | 8 | `ckpt_lsn` | Mốc LSN của checkpoint mới nhất. 0 nếu chưa có |
| 88 | 4 | `wall_floor` | Giây Unix lớn nhất kho từng thấy |
| 92 | 4 | `epoch` | Epoch của lần mở kho gần nhất, xem quy tắc ở dưới |
| 96 | 3996 | dự trữ | Bằng 0 |
| 4092 | 4 | `crc` | CRC32C của byte 0 đến 4091 |

Quy tắc:

- Ghi luân phiên: lần ghi có `sb_seq` lẻ vào bản A, chẵn vào bản B. Mỗi lần ghi kèm fsync.
- Đọc: lấy bản có `crc` đúng và `sb_seq` lớn nhất. Cả hai bản hỏng thì kho không mở được.
- Tạo kho: `format` ghi cả hai bản rồi `Sync`. Bản A có `sb_seq = 1`, bản B có `sb_seq = 2`; hai bản giống nhau ở mọi trường khác: `epoch = 0`, `clean = 0`, `ckpt_first_seg = NONE_U32`, `d0_first_seg = 0`, `ckpt_lsn = 0`.
- `epoch`: mỗi lần mở kho thành công (khôi phục sau crash hoặc khởi động ấm), epoch mới bằng giá trị lớn nhất giữa `epoch` của superblock được chọn và epoch lớn nhất gặp khi chạy lại, cộng 1 (`architecture.md` mục 13.1). Nó được ghi trong superblock cuối của quá trình mở, fsync trước khi shard sang `Ready`. Bản ghi và phần đầu segment ghi trong lần chạy đó mang giá trị mới này.
- `wall_floor` được ghi lại ở mỗi lần ghi superblock (`architecture.md` mục 4.1).

## 9. Checkpoint

Checkpoint là một chuỗi segment thuộc dòng `CKPT`, nối nhau qua `next_seg`, có `chain_seq` lần lượt là 1, 2, 3… Superblock trỏ tới segment đầu. Trong các segment đó là một dãy mục, bắt đầu ở offset 64.

### 9.1 Phần đầu của một mục (16 byte)

| Offset | Cỡ | Trường | Ý nghĩa |
|---|---|---|---|
| 0 | 1 | `kind` | 1 = trang chỉ mục chính, 2 = ô tràn của trang đó, 3 = khúc bảng segment, 4 = trạng thái, 5 = kết thúc |
| 1 | 3 | dự trữ | Bằng 0 |
| 4 | 4 | `len` | Độ dài phần thân |
| 8 | 4 | `id` | Số trang (loại 1 và 2) hoặc số khúc (loại 3) |
| 12 | 4 | `crc` | CRC32C của byte 0 đến 11 và toàn bộ phần thân |

Sau phần thân là byte đệm tới bội của 8. Một mục không vắt qua hai segment: không đủ chỗ thì mục bắt đầu ở segment kế tiếp.

Quy tắc đọc khi mục không vừa segment: nếu số byte còn lại của segment nhỏ hơn 16, hoặc 16 byte kế tiếp đều bằng 0, thì sang segment kế trong chuỗi. Mỗi segment CKPT được ghi bằng đúng một `Write` phủ `[0, min(SEG_SIZE, round_up(fill + 16, BLOCK)))` từ một ảnh đã xoá trắng. Cộng thêm 16 để 16 byte 0 đứng ngay sau mục cuối của segment luôn nằm trong vùng đã ghi, kể cả khi `fill` rơi đúng bội của `BLOCK`.

### 9.2 Phần thân theo loại

| Loại | Phần thân |
|---|---|
| 1 | 4096 byte của 64 bucket chính thuộc trang `p`, trong đó word 7 của mỗi bucket được ghi bằng số ô tràn của chuỗi bucket đó (0 nếu không có) |
| 2 | Dãy ô 8 byte: các ô tràn khác rỗng của 64 chuỗi thuộc trang `p`, xếp theo số bucket tăng dần rồi theo thứ tự duyệt của chuỗi |
| 3 | Dãy mục 32 byte, mỗi mục một segment, xem 9.3 |
| 4 | Trạng thái, xem 9.4 |
| 5 | Rỗng |

Mỗi mục loại 2 chứa tối đa `CKPT_OVF_SLOTS_MAX` ô; nhiều hơn thì thành nhiều mục loại 2 liên tiếp. Các mục loại 2 của trang `p` đứng ngay sau mục loại 1 của trang đó. Trang không có ô tràn thì không có mục loại 2. Ở trang cuối của bảng chính, phần bucket còn thiếu (mục 5) được ghi bằng byte 0.

Mỗi mục loại 3 chứa tối đa `CKPT_SEGTAB_MAX` mục 32 byte, theo `seg_id` tăng dần. `id` của khúc đầu tiên là 0, các khúc sau tăng 1.

Một trang chính cùng toàn bộ ô tràn của nó được chép trong một bước không bị chen (cùng một lần `tick`), nên mỗi chuỗi nhất quán tại thời điểm chép.

Ô chỉ mục được ghi theo ba quy tắc, áp cho cả loại 1 lẫn loại 2:

- Ô trỏ tới bản sao nóng: ghi địa chỉ bản gốc thay cho địa chỉ bản sao, `freq` bằng 0. `span` được tính lại cho bản gốc: `span_of(offset của home, total_len của bản sao − 8)`.
- Ô trỏ tới segment chỉ nằm trong RAM mà không có bản gốc: ghi 0.
- Các ô khác: ghi nguyên, `freq` bằng 0.

Số ô tràn ở word 7 đếm mọi ô của chuỗi có mặt trong dãy loại 2, kể cả ô được ghi bằng 0 theo quy tắc thứ hai.

Khi nạp: bucket chính lấy từ loại 1 (word 7 đặt lại bằng 0), rồi các ô tràn được chèn lại vào bucket tràn mới cấp, nối vào đúng chuỗi theo số đếm ở word 7. Ô ghi ra bằng 0 trong dãy tràn bị bỏ qua khi nạp. Vùng tràn sau khi nạp không có bucket rỗi nào dở dang.

### 9.3 Một mục của bảng segment (32 byte)

| Offset | Cỡ | Trường |
|---|---|---|
| 0 | 4 | `seg_id` |
| 4 | 1 | `state`: 0 `Free`, 1 `Reserved`, 2 `Open`, 3 `Sealed`, 4 `PendingFree` |
| 5 | 1 | `stream` |
| 6 | 2 | dự trữ |
| 8 | 4 | `fill`: byte đã ghi |
| 12 | 4 | `rec_total` |
| 16 | 4 | `rec_live` (ước lượng) |
| 20 | 4 | `max_expire` |
| 24 | 8 | `seg_seq` |

Chỉ ghi segment SSD khác `Free`. Không ghi: segment CKPT của chính checkpoint này (chúng được tìm qua chuỗi `next_seg`); segment CKPT của checkpoint trước; segment trong tập được trả (`architecture.md` mục 12.3 bước 3). Hai loại sau rỗi khi checkpoint có hiệu lực.

Các trường khác của `SegMeta` (`architecture.md` mục 7.1) không được lưu. Khi nạp bảng segment:

- `flushed = durable = fill`.
- Segment D0 nằm trước segment chạy lại và mọi segment D1, D2: `last_lsn = ckpt_lsn`, `first_lsn = 0`.
- Segment D0 từ segment chạy lại trở đi: `first_lsn`, `last_lsn`, `fill` lấy từ lần duyệt khi chạy lại. Chuỗi tìm thấy khi chạy lại thắng bảng segment.

Trạng thái của từng segment sau khi mở kho được dựng lại theo `architecture.md` mục 13.5.

### 9.4 Trạng thái (loại 4)

Phần thân dài 64 byte.

| Offset | Cỡ | Trường | Ý nghĩa |
|---|---|---|---|
| 0 | 8 | `ckpt_lsn` | Mốc cài đặt lúc checkpoint bắt đầu |
| 8 | 8 | `next_lsn` | LSN sẽ cấp kế tiếp, lúc ghi mục này |
| 16 | 8 | `next_seg_seq` | |
| 24 | 4 | `replay_seg` | Segment D0 chứa điểm chạy lại |
| 28 | 4 | `replay_off` | Offset của điểm chạy lại: bội của 8, không nhỏ hơn 64 |
| 32 | 4 | `wall_floor` | |
| 36 | 4 | `n_main_pages` | Số trang chỉ mục chính |
| 40 | 4 | `n_overflow_slots` | Tổng số ô tràn đã ghi |
| 44 | 4 | `n_seg_entries` | Tổng số mục bảng segment |
| 48 | 1 | `has_cache` | 1 nếu ô nhóm cache trong checkpoint này dùng được (chỉ khi tắt êm) |
| 49 | 3 | dự trữ | Bằng 0 |
| 52 | 4 | `epoch` | Epoch của lần chạy đã ghi checkpoint |
| 56 | 8 | `replay_chain_seq` | `chain_seq` của segment `replay_seg` |

Thứ tự mục trong một checkpoint: với mỗi trang chính theo số tăng dần: loại 1 rồi các loại 2 của nó; sau đó các khúc bảng segment; một mục trạng thái; một mục kết thúc.

Checkpoint hợp lệ khi đọc được tới mục kết thúc, mọi `crc` đúng, phần đầu của từng segment trong chuỗi hợp lệ (mục 7.1) với `stream` là `CKPT`, `seg_id` đúng, `store_id` khớp và `chain_seq` đúng thứ tự, và số lượng khớp với mục trạng thái: số mục loại 1 bằng `n_main_pages`, tổng số ô trong các mục loại 2 bằng `n_overflow_slots`, tổng số mục 32 byte trong các mục loại 3 bằng `n_seg_entries`. `n_main_pages = ceil(nbuckets / 64)`.

## 10. Bảng kiểm khi đổi định dạng

Đổi bất cứ trường nào ở trên thì phải:

1. Có `D-n` được duyệt.
2. Tăng `ver` của cấu trúc bị đổi.
3. Sửa file này trong cùng commit.
4. Thêm test đọc một mẫu byte cố định của phiên bản mới.
