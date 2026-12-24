# Trạng thái dự án

File này là nơi duy nhất ghi "đang ở đâu". Agent sửa file này theo lệnh của người và ở cuối mỗi việc.

## Chặng

| Mục | Giá trị |
|---|---|
| Chặng đang mở | 0 |
| Chặng đã đóng | chưa có |

Ô "Chặng đang mở" giữ số chặng vừa đóng cho tới khi chặng sau được mở. Ô "Chặng đã đóng" ghi số chặng đã đóng gần nhất. Hai ô bằng nhau nghĩa là chưa có chặng nào đang mở. Trạng thái spec của một chặng nằm ở dòng đầu của `docs/stages/stage-N.md`.

## Việc của chặng đang mở

Trạng thái: `TODO`, `DOING`, `REVIEW`, `DONE`, và `ĐÃ TÁCH` cho việc đã được tách thành việc khác. Mỗi lúc chỉ một việc ở `DOING`; ngoại lệ duy nhất là một việc vừa bị review trả về.

Bảng không ghi hash. Commit của một việc tra bằng `git log --oneline --grep='^T-N.x:'`.

| Việc | Trạng thái | Ghi chú |
|---|---|---|
| T-0.1 | DONE | `docs/reports/env.md`: 14/14 dòng đạt |
| T-0.2 | DONE | |
| T-0.3 | DONE | ĐẠT ở review lần 10; NÊN SỬA đã sửa |
| T-0.4 | DONE | check.sh, sim.sh (ở chặng 0 chỉ chạy --regressions), bench.sh, regressions.txt |
| T-0.5 | DONE | README mục Chạy cổng, docs/bugs/ |

## Bug đang mở

Chưa có.

## Câu hỏi mở

Agent ghi vào đây khi tài liệu thiếu hoặc mâu thuẫn (luật R8), và khi người đồng ý sửa spec giữa chặng. Câu trả lời của người được ghi ngay dưới câu hỏi.

- **Trước khi mở chặng 3:** người phải xác nhận tài liệu của chặng 3 trở đi đã qua lượt soát cuối (có thể có bản cập nhật cho `docs/architecture.md`, `docs/formats.md` và `docs/stages/stage-3.md` đến `stage-9.md`). Chặng 0, 1, 2 không phụ thuộc điều này.
  Trả lời: chưa có.
- **Ai chạy các bước của người ở chặng 0 đến 2?** (P0, 2026-12-25)
  Trả lời (người): Agent được uỷ quyền tự mở, duyệt spec và đóng chặng 0, 1, 2. Việc có "Review: bắt buộc" được soát bởi một agent con có ngữ cảnh mới, theo đúng mục 5 "review T-N.x". Agent chỉ dừng hỏi khi tài liệu thiếu hoặc mâu thuẫn (R8), khi cần thư viện mới, nới bất biến hay đổi định dạng hoặc giao thức, hoặc khi cổng không qua sau ba lần sửa. Không mở chặng 3.

## Bộ đếm ID

| Loại | Số kế tiếp |
|---|---|
| BUG | 1 |
| D | 22 |
