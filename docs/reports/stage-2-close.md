# Đóng chặng 2

- **Commit cuối:** `2c9c5ba` (trước commit `stage-2: close`)
- **Ngày:** 2026-12-25

## Việc
| Việc | Commit | Review |
|---|---|---|
| T-2.1 | `9c65e18` | ĐẠT ở lần 2 |
| T-2.2 | `5bae23d` | ĐẠT ở lần 3 |
| T-2.3 | `e85ae93` | không cần |
| T-2.4 | `c7252b3` | ĐẠT ở lần 2; phần cập nhật v6 ĐẠT |
| T-2.5 | `094beeb` | ĐẠT ở lần 1 |
| T-2.6 | `1e1bb83` | ĐẠT ở lần 1 |
| T-2.7 | `52800a1` | ĐẠT ở lần 2 |
| T-2.8 | `78cb432` | ĐẠT ở lần 2 |
| T-2.9 | `cd07ffc` | ĐẠT ở lần 2 |
| T-2.10 | `67a734c` | không cần |
| T-2.11 | `9e94484` | không cần |

## Cổng
Mô phỏng đủ, lỗi cấy và H1 chạy ở `cf5ef46`. Sau đó `stage/2` chỉ đổi một file test của server (`crates/emberkv-server/tests/ram_only.rs`), và `check.sh` chạy lại ở `2c9c5ba`.

| Cổng | Lệnh | Kết quả (dòng cuối của lệnh) |
|---|---|---|
| Kiểm nhanh | `scripts/check.sh` | `CHECK OK` |
| Mô phỏng đủ | `scripts/sim.sh full` (`sim-full: 20000 cache-ram`) | `SIM OK 20000` (1 182 giây) |
| Lỗi cấy | `scripts/mutants.sh all` | `MUTANTS OK 4/4` |
| Self-test lint | `scripts/lint-core.sh --self-test` | `LINT SELF-TEST OK` |

## Phép đo
Máy: AMD Ryzen AI 9 365 (20 CPU logic), 13,8 GB RAM, WSL2, kernel 6.18.58.1, bản release.

| Giả thuyết | Ngưỡng | Đo được | Kết quả |
|---|---|---|---|
| H1: RAM chỉ mục mỗi key, kho đủ `max_keys` = 10 000 000 key | không lớn hơn 13 byte | `index_bytes=128665344`, `index_used_slots=10000000`, 12,8665 byte | ĐẠT |

`emberkv-bench mix --keys 1000000 --get-pct 90 --seconds 30 --conns 16 --zipf 0.99`:

| `ops_per_s` | `p50_us` | `p99_us` | `p999_us` |
|---|---|---|---|
| 33226 | 461,8 | 755,7 | 1069,1 |

Thông lượng thấp hơn mốc 100 000 của spec nên đã điều tra. Server tốn khoảng 50 micro giây trong nhân và 3 micro giây trong code của dự án cho mỗi thao tác. Một server echo một luồng (`poll`, `read`, `write`, khung 40 byte, không có code emberkv) trên cùng máy đạt 34 675 thao tác mỗi giây với 16 kết nối, đo ngay sau `mix`. Vậy giới hạn nằm ở TCP loopback của WSL2, không ở driver. Gửi theo lô (`fill`): 1 000 000 PUT trong 2,47 giây, khoảng 400 000 lệnh mỗi giây. Cần đo lại trên Linux chạy thẳng trên máy.

## Lệch so với tài liệu
- D-22: `Index::insert` trả `Result<(), IndexFull>`; PUT chèn ô với địa chỉ giữ chỗ trước khi ghi bản ghi (`architecture.md` mục 9.2 đã sửa theo).
- D-23: khung driver tự trả lời cũng tính vào giới hạn gửi dồn.
- `Driver::local_addr` được thêm vào Hợp đồng T-2.8 (ghi ở `docs/STATE.md`).
- `ERR_FULL` không xảy ra được trong kịch bản chỉ có nhóm cache: `tick` sau mỗi sự kiện luôn đẩy đủ chỗ. Đường đẩy khẩn được chạy ở `crates/emberkv-sim/tests/stage2_burst.rs`; `ERR_FULL` được unit test của lõi phủ.
- Server nghe ở `127.0.0.1` vì spec không nêu địa chỉ. `emberkv-bench` có thêm lệnh con `stats` để `bench.sh` đọc bộ đếm.
- Khi đẩy khẩn, bản ghi nóng không còn chỗ ở `RAM_HOT` thì bị bỏ. Đúng `architecture.md` mục 8.1, nhưng một đợt PUT dồn có thể bỏ cả một segment bản ghi đang được đọc.

## Bug của chặng
| Bug | Trạng thái | Bất biến |
|---|---|---|
| (không có) | | |

Hai lỗi được sửa trong review T-2.9, trước khi merge: kết nối bị đóng khi nhân huỷ một lần gửi lúc có tín hiệu dồn dập; kết nối vừa được nhận lúc driver bị huỷ thì không được đóng. Test của server từng trượt ngẫu nhiên vì tiến trình con thừa hưởng cổng của test khác; đã sửa ở `2c9c5ba`.

## File lõi nên đọc lại
- `crates/emberkv-core/src/ops.rs`: thứ tự các bước của PUT và bảng xử lý ứng viên.
- `crates/emberkv-core/src/ram.rs`: đẩy vùng mới, vùng nóng và đẩy khẩn.
- `crates/emberkv-core/src/check.rs`: cái gì được kiểm cho INV-7, INV-8, INV-15.
- `crates/emberkv-uring/src/driver.rs`: các khối `unsafe`, tuổi thọ bộ đệm, trình tự dừng.

## Điều mang sang chặng sau
- Địa chỉ giữ chỗ của PUT nằm ở segment 0. Từ chặng 3, segment 0 là segment SSD thật; an toàn chỉ nhờ không bản ghi nào ngắn bằng `REC_ALIGN`.
- Client đóng hẳn khi còn nợ trả lời chỉ được phát hiện lúc gửi trả lời. Điều này đáng kể khi lệnh phải chờ SSD.
- `check_ram_budget` chỉ đếm segment RAM; T-3.3 phải đếm cả ảnh D0.
- T-3.1 và T-3.2 đã làm xong trên nhánh việc trước khi chặng 2 đóng.
- Người xác nhận đóng chặng: người dùng uỷ quyền đóng chặng không cần chờ; người dùng đọc lại báo cáo này sau.
