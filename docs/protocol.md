# Giao thức mạng

Giao thức nhị phân trên TCP. Mọi số little-endian. Hiện thực: `emberkv-proto` và `HELLO` ở chặng 2; định tuyến nhiều shard ở chặng 8. Đổi giao thức cần một `D-n`.

## 1. Khung

Mỗi thông điệp là một khung: 4 byte độ dài, rồi phần thân.

```
frame_len : u32      số byte của phần thân, không tính 4 byte này
body      : frame_len byte
```

Hằng của giao thức, khai báo ở `emberkv-proto`:

| Tên | Giá trị | Ý nghĩa |
|---|---|---|
| `PROTO_VER` | 1 | Phiên bản giao thức, trả về trong `HELLO` |
| `FRAME_REQ_MIN` | 12 | `frame_len` nhỏ nhất của request: cỡ phần cố định ở mục 2 |
| `FRAME_REQ_MAX` | 1 048 576 | `frame_len` lớn nhất của request |
| `FRAME_RESP_MIN` | 8 | `frame_len` nhỏ nhất của response: cỡ phần cố định ở mục 3 |

`KEY_MAX` và `VAL_MAX` lấy từ `emberkv-hash`. `CONN_PENDING_MAX` có trong bảng ở `formats.md` mục 1.

`frame_len` của request nhỏ hơn `FRAME_REQ_MIN` hoặc lớn hơn `FRAME_REQ_MAX` thì server đóng kết nối. `frame_len` của response nhỏ hơn `FRAME_RESP_MIN` hoặc lớn hơn `FRAME_RESP_MIN + 65 536` thì client đóng kết nối.

Trong code, khung request là `RequestFrame`, khung response là `ResponseFrame`, mã lệnh là enum `Opcode`, mã trạng thái là enum `Status`. Hai enum có `#[repr(u8)]` và mã số như các bảng ở mục 2 và 3.

## 2. Request

| Offset trong thân | Cỡ | Trường | Ý nghĩa |
|---|---|---|---|
| 0 | 1 | `opcode` | Xem bảng lệnh |
| 1 | 1 | `class` | 0 = cache, 1 = bền. Lệnh không cần nhóm dùng 0 |
| 2 | 2 | `key_len` | 0 với lệnh không có key |
| 4 | 4 | `req_id` | Do client chọn; server gửi lại nguyên vẹn |
| 8 | 4 | `ttl_s` | Chỉ PUT dùng. 0 là không hết hạn. Hạn tính từ lúc request tới shard. Ở lệnh khác, server bỏ qua trường này |
| 12 | `key_len` | key | |
| tiếp | phần còn lại | value | Chỉ PUT có. Độ dài là `frame_len - FRAME_REQ_MIN - key_len` |

| `opcode` | Lệnh | Tên trong `Opcode` | Có key | Có value |
|---|---|---|---|---|
| 0 | `HELLO` | `Hello` | không | không |
| 1 | `GET` | `Get` | có | không |
| 2 | `PUT` | `Put` | có | có (được phép rỗng) |
| 3 | `DELETE` | `Delete` | có | không |
| 4 | `STATS` | `Stats` | không | không |

## 3. Response

| Offset trong thân | Cỡ | Trường | Ý nghĩa |
|---|---|---|---|
| 0 | 1 | `status` | Xem bảng trạng thái |
| 1 | 3 | dự trữ | Bằng 0 |
| 4 | 4 | `req_id` | Của request tương ứng |
| 8 | phần còn lại | payload | Tuỳ lệnh |

| `status` | Tên | Tên trong `Status` | Khi nào |
|---|---|---|---|
| 0 | `OK` | `Ok` | Thành công |
| 1 | `NOT_FOUND` | `NotFound` | GET không thấy key, hoặc key đã hết hạn |
| 2 | `ERR_FULL` | `ErrFull` | Không còn chỗ cho lệnh ghi. Chỉ PUT (cả hai nhóm) và DELETE nhóm bền nhận mã này |
| 3 | `ERR_TOO_LARGE` | `ErrTooLarge` | Khung trong giới hạn ở mục 1 nhưng key dài hơn `KEY_MAX` hoặc value dài hơn `VAL_MAX`. Kết nối được giữ |
| 4 | `ERR_BAD_REQUEST` | `ErrBadRequest` | `opcode` lạ, `class` lạ, `key_len` vượt phần thân, `key_len` bằng 0 ở lệnh cần key, `key_len` khác 0 ở `HELLO` và `STATS`, byte thừa sau key ở lệnh không có value (GET, DELETE, `HELLO`, `STATS`), hoặc dùng nhóm bền khi server chạy `--ram-only` |
| 5 | `ERR_WRONG_SHARD` | `ErrWrongShard` | Key không thuộc shard nhận lệnh |
| 6 | `ERR_CORRUPT` | `ErrCorrupt` | Chỉ GET nhóm bền nhận mã này: có bản ghi ứng viên vẫn hỏng sau khi đã đọc lại, và không ứng viên nào khác khớp key |
| 7 | `ERR_SHUTTING_DOWN` | `ErrShuttingDown` | Request tới sau khi shard bắt đầu tắt |
| 8 | `ERR_NOT_READY` | `ErrNotReady` | Request tới trước khi shard sang `Ready` |

Mỗi mã lỗi chỉ được trả trong đúng hoàn cảnh ghi ở bảng (INV-23).

Payload:

- `GET` với `OK`: value.
- `HELLO` với `OK`: xem mục 4.
- `STATS` với `OK`: văn bản UTF-8, mỗi dòng `tên=giá trị`, tên và thứ tự theo bảng ở `architecture.md` mục 19.
- Mọi trường hợp khác: rỗng.

## 4. HELLO

`HELLO` do lớp điều khiển (`emberkv-uring`) trả lời từ `Hello` mà `emberkv-server` truyền vào; lõi không tham gia. Shard nào cũng trả lời được. `emberkv-server` dựng `Hello` từ superblock của từng shard. Khi chạy `--ram-only`, `nshards` là 1 và `hash_seed` lấy từ `--hash-seed`, mặc định 0 (`architecture.md` mục 17).

Payload dài 24 byte, ứng với struct `Hello` của `emberkv-proto`:

| Offset trong payload | Cỡ | Trường |
|---|---|---|
| 0 | 4 | `proto_ver`, bằng `PROTO_VER` |
| 4 | 2 | `shard_id` của shard trả lời |
| 6 | 2 | `nshards` |
| 8 | 8 | `hash_seed` |
| 16 | 2 | `key_max`, bằng `KEY_MAX` |
| 18 | 2 | dự trữ, bằng 0 |
| 20 | 4 | `val_max`, bằng `VAL_MAX` |

## 5. Quy tắc

1. **Thứ tự.** Server có thể trả lời không theo thứ tự request trên một kết nối, vì có lệnh phải chờ SSD. Client ghép trả lời với request bằng `req_id`.
2. **Thứ tự theo key.** Hai lệnh trên cùng một key gửi trên cùng một kết nối được áp dụng theo đúng thứ tự gửi.
3. **Một request, một response.** Mỗi request hợp lệ về khung nhận đúng một response, trừ khi kết nối đóng trước.
4. **Gửi dồn.** Client được gửi nhiều request liền nhau mà không chờ. Server ngừng đọc một kết nối khi nó có `CONN_PENDING_MAX` request chưa trả lời, và đọc tiếp khi con số này giảm. Một request là "chưa trả lời" khi nó đã được đưa vào máy mà byte cuối của response chưa được ghi vào socket. Khung mà driver tự trả lời (`HELLO`, khung bị từ chối ở lớp khung) cũng tính là chưa trả lời cho tới khi byte cuối của response được ghi (D-23).
5. **Định tuyến.** Client tính `h` theo `formats.md` mục 2 và gửi tới shard `(hs * nshards) >> 16`. Shard thứ `i` nghe ở cổng `port_base + i`.
6. **Khung hỏng.** `frame_len` của request nằm ngoài giới hạn ở mục 1: server đóng kết nối. Sai ở các trường bên trong: server trả `ERR_BAD_REQUEST` hoặc `ERR_TOO_LARGE` theo bảng ở mục 3, và giữ kết nối.

## 6. Ý nghĩa của "đã xác nhận"

| Lệnh | `OK` nghĩa là |
|---|---|
| PUT nhóm cache | Bản ghi đã nằm trong RAM. Có thể mất bất cứ lúc nào |
| PUT nhóm bền | Bản ghi đã được fsync. Còn sau mọi crash |
| DELETE nhóm cache | Key không còn trả về được, cho tới khi được ghi lại |
| DELETE nhóm bền | Lệnh xoá đã được fsync. `OK` được trả dù key có tồn tại hay không |
| GET | Value là bản mới nhất đã xác nhận tại thời điểm shard xử lý lệnh |

Lệnh ghi nhận mã khác `OK` thì không có hiệu lực. Lệnh ghi không nhận được response vì kết nối đã đóng thì có kết quả không rõ: nó có thể đã có hiệu lực, có thể không.
