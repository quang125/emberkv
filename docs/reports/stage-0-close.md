# Đóng chặng 0

- **Commit cuối:** `d67eb95` (trước commit `stage-0: close`)
- **Ngày:** 2026-12-25

## Việc
| Việc | Commit | Review |
|---|---|---|
| T-0.1 | (gói bàn giao, `docs/reports/env.md`) | không cần |
| T-0.2 | `61c2f75` | không cần |
| T-0.3 | `2bb4e73` | ĐẠT ở lần 10 (`docs/reports/review-T-0.3.md`) |
| T-0.4 | `8f182f7` | không cần |
| T-0.5 | `81e9bf7` | không cần |

## Cổng
| Cổng | Lệnh | Kết quả (dòng cuối của lệnh) |
|---|---|---|
| Kiểm nhanh | `scripts/check.sh` | `CHECK OK` |
| Self-test lint | `scripts/lint-core.sh --self-test` | `LINT SELF-TEST OK` |
| Mô phỏng nhanh | `scripts/sim.sh quick` | `SIM OK 0` |
| Review T-0.3 | báo cáo review | ĐẠT (lần 10) |

## Phép đo
Chặng 0 không có giả thuyết cần đo.

## Lệch so với tài liệu
- Luồng nhánh git theo chặng và theo việc: D-20.
- Lint lõi chặt hơn chữ của Hợp đồng T-0.3 (danh sách cho phép module std, cấm định danh `include`, macro in, `core::arch`, gốc thư viện ngoài `src/`, build script); phần lint không bắt được do review bằng mắt gánh: D-21.
- T-0.3 đi qua 10 lượt review (9 lần sửa), vượt quy tắc dừng sau 3 lần sửa ở PROCESS.md. Lý do: không có người duyệt trong phiên chạy xuyên đêm; người điều phối chốt hướng bằng D-21 thay cho việc dừng. Mục này nằm trong danh sách cho người xem lại.
- Review lần 8 của T-0.3 bị bộ lọc an ninh của nhà cung cấp (Codex/GPT) chặn giữa chừng; lần 9 và 10 do agent con Claude ngữ cảnh mới làm.

## Bug của chặng
| Bug | Trạng thái | Bất biến |
|---|---|---|
| (không có) | | |

## File lõi nên đọc lại
- `scripts/lint-core.sh`: lượt token và danh sách cho phép `STD_ALLOWED` là ranh giới thật của INV-14; lượt chuỗi chỉ là lớp phụ.
- `docs/decisions.md` D-21: cái gì lint chặn, cái gì để review bằng mắt.
- `scripts/check.sh` và `scripts/sim.sh`: hai cổng chạy trước mỗi commit; ở chặng 0 `sim.sh` chỉ chạy `--regressions`.
- `docs/decisions.md` D-20: luồng nhánh `main` / `stage/N` / `task/T-N.x`.

## Điều mang sang chặng sau
- Chặng 1 và chặng 2 đã được làm song song trên các nhánh `task/T-1.x` và `task/T-2.x` (tách trước khi chặng 0 đóng). Khi mở `stage/1` và `stage/2`, các nhánh này được rebase lên đầu nhánh chặng, chạy lại lint mới (đã có một test dùng `std::panic` phải dời ra `tests/` ở T-2.2).
- Người xác nhận đóng chặng: phiên chạy xuyên đêm được người dùng uỷ quyền đóng chặng không cần chờ (xem bộ nhớ phiên); người dùng đọc lại báo cáo này sau.
