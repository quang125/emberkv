# emberkv: luật của repo (luôn nạp)

Repo này xây một kho key-value lai RAM và SSD bằng Rust. `emberkv` là tên dự án (D-6).
Tài liệu trong `docs/` là nguồn sự thật. Code đi theo tài liệu, không ngược lại.
Quy trình đầy đủ nằm ở `process/PROCESS.md`. File này chỉ giữ phần phải nhớ mọi lúc.

## Trước khi sửa bất cứ file nào

1. Đọc `docs/STATE.md` để biết chặng đang mở và việc đang làm.
2. Đọc `docs/stages/stage-N.md` của chặng đang mở.
3. Đọc các mục tài liệu mà việc đang làm trỏ tới (mục "Đọc trước" của việc đó).
4. In đúng một dòng `Đã nạp: <danh sách file>` rồi mới bắt đầu.

Sau khi ngữ cảnh bị nén, hoặc khi mở phiên mới, làm lại cả bốn bước.

## Luật cứng

| ID | Luật |
|---|---|
| R1 | **Nguồn gốc.** Mọi thay đổi phải thuộc một việc `T-N.x` của chặng đang mở, một `BUG-n` đang mở, một quyết định `D-n` đã được người duyệt, hoặc một bước quy trình do người ra lệnh (mở chặng, duyệt spec, đóng chặng, review, trả lời câu hỏi mở, sửa spec được người đồng ý). Không thuộc cái nào thì dừng và hỏi. |
| R2 | **Tài liệu là sự thật.** Code lệch tài liệu thì dừng. Hoặc sửa code cho khớp, hoặc đề xuất `D-n` để sửa tài liệu và chờ người duyệt. Tài liệu và code đổi trong cùng một commit. |
| R3 | **Cổng đỏ là chưa xong.** Một việc chỉ xong khi `scripts/check.sh` và cổng mô phỏng của việc đó đều qua. Không tắt test, không sửa test cho dễ qua, không nới bất biến. |
| R4 | **Lõi thuần.** `emberkv-core` không I/O, không đồng hồ, không số ngẫu nhiên, không luồng, không `HashMap`/`HashSet` chuẩn, không `unsafe`. `scripts/lint-core.sh` kiểm điều này. |
| R5 | **Thư viện ngoài.** Chỉ dùng thư viện có trong bảng ở `docs/architecture.md` mục 2. Thêm mới cần một `D-n`. |
| R6 | **Bug thành test.** Lỗi nào cũng phải có test tái hiện (seed mô phỏng hoặc unit test) trước khi sửa. |
| R7 | **Một việc, một commit code.** Commit review và commit sửa sau review tính riêng. Tiền tố message: theo bảng "Tiền tố commit" ngay dưới bảng luật này. |
| R8 | **Không đoán.** Tài liệu thiếu hoặc mâu thuẫn thì ghi vào `docs/STATE.md` mục "Câu hỏi mở" rồi hỏi người. Không tự chọn cách hiểu. |
| R9 | **Không sửa quy trình.** Không sửa `AGENTS.md`, `CLAUDE.md`, `process/` trừ khi người yêu cầu rõ. |
| R10 | **Ngôn ngữ.** Tài liệu viết tiếng Việt. Tên định danh, comment trong code và commit message viết tiếng Anh. Comment tiếng Việt trong các khối "Hợp đồng" là lời giải thích của spec; khi chép vào code thì viết lại bằng tiếng Anh. Tiền tố commit giữ đúng như bảng dưới, kể cả hai nhãn `ĐẠT` và `CHẶN`. |
| R11 | **Chỉ dữ liệu giả lập.** Chỉ dùng dữ liệu tự sinh hoặc trace công khai. Không đưa code, tài khoản hay dữ liệu của bất kỳ công ty nào vào repo. |
| R12 | **Không tự mở chặng.** Mở và đóng chặng là quyết định của người. |

Tiền tố commit (luật R7):

| Tiền tố | Dùng cho |
|---|---|
| `T-N.x: <summary> [INV-a, INV-b]` | Commit của việc. Bỏ phần ngoặc vuông khi việc không có bất biến liên quan |
| `T-N.x: fix review <summary>` | Sửa sau một review có `CHẶN` |
| `review T-N.x: ĐẠT` hoặc `review T-N.x: CHẶN` | Báo cáo review và dòng trạng thái của việc |
| `BUG-n: <summary>` | Sửa bug, kèm test tái hiện |
| `D-n: <summary>` | Thay đổi theo một quyết định đã duyệt, khi không nằm trong một việc |
| `stage-N: open`, `stage-N: close`, `stage-N: split T-N.x` | Bước quy trình của chặng |
| `docs: <summary>` | Nhập gói, câu trả lời cho câu hỏi mở, sửa spec được người đồng ý |

## Đọc gì cho việc gì

| Khi làm | Đọc |
|---|---|
| Bất cứ việc gì | `docs/STATE.md`, spec chặng đang mở |
| Cấu trúc dữ liệu, byte trên đĩa | `docs/formats.md` |
| Luồng xử lý, thuật toán, ranh giới crate | `docs/architecture.md` |
| Giao thức mạng, client | `docs/protocol.md` |
| Bộ mô phỏng, mô hình tham chiếu, tiêm lỗi | `docs/sim.md` |
| Viết hoặc sửa test cho một bất biến | `docs/invariants.md` |
| Thấy cần làm khác tài liệu | `docs/decisions.md`, rồi `process/PROCESS.md` mục 7 |
| Muốn hiểu vì sao thiết kế như vậy | `docs/design.md` |

## Lệnh của người

Người dùng nói bằng lời thường. Ánh xạ sang hành động như sau; chi tiết từng lệnh ở `process/PROCESS.md` mục 5.

| Người nói | Việc phải làm |
|---|---|
| "mở chặng N" | Soát spec chặng N với code hiện có, viết phần bổ sung vào spec dưới dạng đề xuất, nêu câu hỏi, chờ người trả lời |
| "duyệt spec chặng N" | Áp câu trả lời của người vào spec, đặt `ĐÃ DUYỆT`, ghi danh sách việc vào `STATE.md`, commit `stage-N: open` |
| "làm T-N.x" | Thực hiện đúng một việc theo vòng lặp việc |
| "review T-N.x" | Soát bằng mắt mới. Viết báo cáo và ghi kết luận vào dòng của việc trong `STATE.md`. Không sửa code |
| "đóng chặng N" | Chạy cổng chặng, đo giả thuyết, viết báo cáo đóng chặng |
| "báo bug ..." | Mở `BUG-n`, viết test tái hiện trước |
| "đề xuất đổi ..." | Viết `D-n` ở trạng thái ĐỀ XUẤT, chờ duyệt |
| "tiếp tục" | Đọc `STATE.md`, làm việc kế tiếp chưa xong của chặng đang mở |

## Dừng lại và hỏi khi

- Việc cần sửa file ngoài "Chạm file" của nó và ngoài danh sách "Luôn thuộc phạm vi".
- Cổng không qua sau ba lần sửa.
- Phải chọn giữa hai cách hiểu tài liệu.
- Cần thêm thư viện, nới bất biến, đổi định dạng trên đĩa hoặc đổi giao thức.
- Sắp xoá dữ liệu, xoá nhánh, hoặc ghi đè lịch sử git.

Năm tình huống đã có lối ra sẵn ở `process/PROCESS.md` mục 10: tách việc, bug do agent tự thấy, sửa spec giữa chặng, cổng chạy lâu, cổng không qua sau ba lần sửa.

## Luôn thuộc phạm vi của mọi việc

Một việc được sửa các thứ sau mà không cần chúng có trong "Chạm file":

- `docs/STATE.md`.
- `Cargo.lock`.
- Dòng `mod`, `pub mod`, `pub use` trong `lib.rs` hoặc `main.rs` của crate mà việc chạm.
- Mục `[dependencies]`, `[dev-dependencies]` trong `Cargo.toml` của crate mà việc chạm, chỉ cho thư viện có trong bảng ở `docs/architecture.md` mục 2 hoặc crate trong workspace theo sơ đồ phụ thuộc ở mục 3.
- `crates/emberkv-core/src/stats.rs` khi việc thêm bộ đếm có trong bảng ở `docs/architecture.md` mục 19.
- File test dưới `tests/` của crate mà việc chạm, và dưới `crates/emberkv-sim/tests/` cho test cần đĩa giả.
- `crates/emberkv-sim/mutants/` và `crates/emberkv-sim/regressions.txt`.
