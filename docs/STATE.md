# Trạng thái dự án

File này là nơi duy nhất ghi "đang ở đâu". Agent sửa file này theo lệnh của người và ở cuối mỗi việc.

## Chặng

| Mục | Giá trị |
|---|---|
| Chặng đang mở | 2 |
| Chặng đã đóng | 2 |

Ô "Chặng đang mở" giữ số chặng vừa đóng cho tới khi chặng sau được mở. Ô "Chặng đã đóng" ghi số chặng đã đóng gần nhất. Hai ô bằng nhau nghĩa là chưa có chặng nào đang mở. Trạng thái spec của một chặng nằm ở dòng đầu của `docs/stages/stage-N.md`.

## Việc của chặng đang mở

Trạng thái: `TODO`, `DOING`, `REVIEW`, `DONE`, và `ĐÃ TÁCH` cho việc đã được tách thành việc khác. Mỗi lúc chỉ một việc ở `DOING`; ngoại lệ duy nhất là một việc vừa bị review trả về.

Bảng không ghi hash. Commit của một việc tra bằng `git log --oneline --grep='^T-N.x:'`.

| Việc | Trạng thái | Ghi chú |
|---|---|---|
| T-2.1 | DONE | ĐẠT ở review lần 2; NÊN SỬA đã sửa |
| T-2.2 | DONE | ĐẠT ở review lần 3; D-22 |
| T-2.3 | DONE | segtab.rs: bảng segment, kho segment trong RAM, hàng đợi FIFO |
| T-2.4 | DONE | ĐẠT ở review lần 2; bản cập nhật v6 ĐẠT cùng review T-2.5 |
| T-2.5 | DONE | ĐẠT ở review lần 1; NÊN SỬA đã sửa |
| T-2.6 | DONE | ĐẠT ở review lần 1; NÊN SỬA đã sửa |
| T-2.7 | DONE | ĐẠT ở review lần 2 |
| T-2.8 | DONE | ĐẠT ở review lần 2; NÊN SỬA đã sửa |
| T-2.9 | DONE | ĐẠT ở review lần 2; NÊN SỬA đã sửa; D-23 |
| T-2.10 | DONE | server một shard --ram-only, thư viện client |
| T-2.11 | DONE | emberkv-bench fill, mix, stats; scripts/bench.sh h1 |

## Bug đang mở

Chưa có.

## Câu hỏi mở

Agent ghi vào đây khi tài liệu thiếu hoặc mâu thuẫn (luật R8), và khi người đồng ý sửa spec giữa chặng. Câu trả lời của người được ghi ngay dưới câu hỏi.

- **Trước khi mở chặng 3:** người phải xác nhận tài liệu của chặng 3 trở đi đã qua lượt soát cuối (có thể có bản cập nhật cho `docs/architecture.md`, `docs/formats.md` và `docs/stages/stage-3.md` đến `stage-9.md`). Chặng 0, 1, 2 không phụ thuộc điều này.
  Trả lời (người, 2026-12-25): đã gộp bản cập nhật 2026-12-25, tài liệu chặng 3 trở đi đã qua lượt soát cuối.
- **Ai chạy các bước của người ở chặng 0 đến 2?** (P0, 2026-12-25)
  Trả lời (người): Agent được uỷ quyền tự mở, duyệt spec và đóng chặng 0, 1, 2. Việc có "Review: bắt buộc" được soát bởi một agent con có ngữ cảnh mới, theo đúng mục 5 "review T-N.x". Agent chỉ dừng hỏi khi tài liệu thiếu hoặc mâu thuẫn (R8), khi cần thư viện mới, nới bất biến hay đổi định dạng hoặc giao thức, hoặc khi cổng không qua sau ba lần sửa. Không mở chặng 3.
  Trả lời (người, 2026-12-25, sau đó): xong chặng 2 thì chạy tiếp chặng 3 đến 9 theo cùng cách uỷ quyền.
- T-2.6: mở rộng `locate_panic` trong `crates/emberkv-sim/src/cli.rs` cho máy `Shard` khi thêm kịch bản vào `runner.rs`, nếu không lỗi PANIC được báo mà không có số bước (quyết định của người điều phối khi đóng chặng 1)
  Trả lời (2026-12-25): đã làm ở T-2.6.
- T-2.8: `Driver::local_addr` không có trong Hợp đồng gốc, test cần nó để biết cổng khi bind cổng 0.
  Trả lời (người điều phối, theo uỷ quyền, 2026-12-25): đồng ý, đã thêm vào Hợp đồng T-2.8 trong `docs/stages/stage-2.md`.
- T-2.6: chuyển các test nhiều sự kiện của T-2.4 (Rig) sang Harness trong crates/emberkv-sim/tests/ khi mở chặng 2 (quyết định của người điều phối ở review T-2.4 lần 2)
  Trả lời (2026-12-25): đã làm ở T-2.6.

## Bộ đếm ID

| Loại | Số kế tiếp |
|---|---|
| BUG | 1 |
| D | 24 |
