# emberkv

Một kho key-value chạy trên một máy, dùng RAM và SSD như một hệ thống nhất, viết bằng Rust. `emberkv` là tên dự án (D-6).

Thư mục này là **gói bàn giao**: nó chứa tài liệu, quy trình và danh sách việc, chưa có dòng code nào. Một agent viết code đọc gói này và xây dự án qua mười chặng. Người chỉ đọc, quyết, và duyệt.

## Bắt đầu trên máy cá nhân

1. Cần Linux có kernel từ 6.1. Trên Windows, cài WSL2 với Ubuntu 22.04 trở lên (Ubuntu 22.04 cài trực tiếp trên máy cần kernel HWE từ 6.1). **Người** tự chạy các lệnh cài, vì chúng cần `sudo` và có hỏi đáp:

   ```
   sudo apt update && sudo apt install -y build-essential git curl zstd
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
   . "$HOME/.cargo/env"
   git config --global user.name "<tên>" && git config --global user.email "<email>"
   ```

2. Giải nén gói vào một thư mục trống **bên trong hệ file của Linux**, ví dụ `~/code/emberkv`. Trên WSL2, đừng đặt dưới `/mnt/c/`.
3. Mở agent viết code trong thư mục đó.
4. Dán prompt **P0** trong `process/PROMPTS.md`. Agent đọc luật, tóm tắt lại, nêu chỗ nó thấy thiếu, và kiểm môi trường. Nó chưa tạo file nào.
5. Trả lời các câu hỏi của agent, rồi dán prompt **P2** với `T-0.1`. Từ đây đi theo `docs/stages/stage-0.md`.

Một chặng điển hình: P1 để mở chặng, P9 để duyệt spec, lặp P2 cho từng việc (thêm P3 ở phiên mới cho việc cần review), P4 để đóng chặng.

Tên `emberkv` đã chốt ở D-6. Muốn đổi nữa thì đổi trước việc T-0.2.

## Chạy cổng

Ba lệnh máy dùng để quyết một việc đã xong hay chưa, chạy từ bất kỳ thư mục nào trong repo:

- `scripts/check.sh`: định dạng, clippy không cảnh báo, toàn bộ test và lint lõi; dòng cuối `CHECK OK`.
- `scripts/sim.sh quick`: chạy bộ mô phỏng trên các seed hồi quy và bộ seed nhanh; dòng cuối `SIM OK <n>`.
- `scripts/sim.sh full`: như `quick` nhưng với bộ seed đầy đủ của cổng chặng, ghi thêm vào `target/sim-full.log`; dòng cuối `SIM OK <n>`.

## Trong gói có gì

| File | Nội dung | Ai đọc |
|---|---|---|
| `AGENTS.md` | Luật luôn có hiệu lực: 12 luật cứng, tiền tố commit, đọc gì cho việc gì, lệnh của người, file luôn thuộc phạm vi | Agent, mọi phiên |
| `CLAUDE.md` | Trỏ sang `AGENTS.md` | Công cụ nào tìm file tên này |
| `process/PROCESS.md` | Quy trình: vai trò, cổng, vòng lặp chặng và việc, vòng review, thủ tục đổi thiết kế | Agent; người đọc một lần |
| `process/PROMPTS.md` | Mười một prompt dán sẵn, P0 đến P10 | Người |
| `process/TEMPLATES.md` | Mẫu việc, spec chặng, quyết định, bug, báo cáo | Agent |
| `docs/STATE.md` | Đang ở chặng nào, việc nào xong | Cả hai, mọi phiên |
| `docs/design.md` | Thiết kế tổng thể và tám giả thuyết phải đo | Người; agent khi cần biết lý do |
| `docs/architecture.md` | Thiết kế chi tiết: crate, kiểu, thuật toán, từng đường xử lý | Agent |
| `docs/formats.md` | Từng byte trong RAM và trên SSD | Agent |
| `docs/protocol.md` | Giao thức mạng | Agent |
| `docs/sim.md` | Bộ mô phỏng tất định, các quy tắc kiểm, lỗi cấy | Agent |
| `docs/invariants.md` | 24 bất biến, mỗi cái có ID và cách kiểm bằng máy | Agent |
| `docs/decisions.md` | Các quyết định đã chốt, D-1 đến D-19 | Cả hai |
| `docs/roadmap.md` | Mười chặng, cổng của từng chặng, máy cần có | Người |
| `docs/stages/stage-0.md` … `stage-9.md` | Việc của từng chặng kèm tiêu chí nghiệm thu | Agent |

## Mười chặng

| Chặng | Kết quả | Spec |
|---|---|---|
| 0 | Môi trường, workspace rỗng, script cổng | Đầy đủ |
| 1 | Bộ đệm, băm, kiểu cơ sở, bộ mô phỏng | Đầy đủ |
| 2 | Server cache thuần RAM qua mạng | Đầy đủ |
| 3 | Nhóm bền sống qua crash, trong mô phỏng | Đầy đủ |
| 4 | Dữ liệu lớn hơn RAM, chạy trên file thật | Mục tiêu và nghiệm thu |
| 5 | Cache tràn xuống SSD | Mục tiêu và nghiệm thu |
| 6 | Checkpoint, khôi phục nhanh, tắt êm | Mục tiêu và nghiệm thu |
| 7 | Bộ dọn nhóm bền | Mục tiêu và nghiệm thu |
| 8 | Nhiều shard | Mục tiêu và nghiệm thu |
| 9 | Chiến dịch đo, báo cáo cuối | Mục tiêu và nghiệm thu |

Spec của chặng 4 đến 9 cố ý dừng ở mức "làm gì và thế nào là xong". Phần "chạm file nào, chữ ký hàm ra sao" được agent viết vào spec lúc mở chặng (P1), dựa trên code thật khi đó, và người duyệt (P9) trước khi bắt đầu.

## Quy trình, trong một trang

- **Tài liệu là sự thật.** Code lệch tài liệu thì dừng: sửa code, hoặc đề xuất một quyết định `D-n` để sửa tài liệu.
- **Mọi thay đổi có nguồn gốc.** Nó thuộc một việc `T-N.x`, một bug `BUG-n`, một quyết định `D-n`, hoặc một bước quy trình do người ra lệnh.
- **Máy quyết xong hay chưa.** `scripts/check.sh` và `scripts/sim.sh` phải xanh. Lỗi cấy vào code phải bị `scripts/mutants.sh` bắt. Agent không tự tuyên bố xong.
- **Mắt mới soát việc khó.** Việc có ghi "Review: bắt buộc" được một phiên agent khác soát lại. Phiên đó chỉ viết báo cáo và đổi trạng thái của việc, không sửa code.
- **Người mở và đóng chặng.** Agent không tự chuyển chặng.
- **Bug thành test.** Mỗi lỗi có một seed mô phỏng hoặc unit test tái hiện trước khi được sửa.
- **Giả thuyết trượt không bị giấu.** Mỗi phép đo nhận `ĐẠT`, `TRƯỢT` hoặc `CHƯA KẾT LUẬN`. Trượt không chặn việc đóng chặng; người quyết chấp nhận hay mở `D-n`. Không đổi ngưỡng sau khi đã thấy số.

## Việc của người

- Mỗi lần mở chặng: đọc spec chặng, trả lời câu hỏi, duyệt.
- Trong chặng: trả lời khi agent dừng lại hỏi, duyệt các `D-n`, chạy P3 ở phiên mới cho việc cần review.
- Mỗi lần đóng chặng: đọc báo cáo, đọc vài file lõi, dùng prompt P8 để agent giảng lại một đường xử lý.

Chặng 3 (ghi bền và khôi phục), chặng 6 (checkpoint) và chặng 7 (bộ dọn) là ba nơi đáng đọc code kỹ nhất.

## Giả định của gói này

Các điểm sau đã được chốt trong `docs/decisions.md`. Muốn đổi thì đổi trước khi bắt đầu chặng 0, bằng cách sửa quyết định tương ứng và các tài liệu trỏ tới nó.

- Ngôn ngữ là Rust (D-1). Lõi là một máy trạng thái thuần, không tự làm I/O (D-2).
- Vòng lặp io_uring tự viết, mỗi shard một luồng (D-3). Thư viện ngoài lúc chạy chỉ có `io-uring` và `libc`; hai thư viện nữa chỉ dùng trong test (D-4).
- Phát triển trên WSL2 hoặc Linux. Các phép đo từ chặng 4 đến 8 nên chạy trên Linux trực tiếp trên máy; chặng 9 bắt buộc (D-5).
- Quy trình là bản tự viết ở `process/`, không cài khung nào (D-7).

## Hai điều cần biết trước

- **Chỉ dùng dữ liệu tự sinh hoặc trace công khai.** Không đưa code, tài khoản hay dữ liệu của bất kỳ công ty nào vào repo này (luật R11).
- **Tài liệu này chưa từng được chạy.** Nó đã được soát chéo, nhưng chưa có dòng code nào kiểm nó. Agent sẽ tìm thấy chỗ thiếu; luật R8 bảo nó dừng lại hỏi thay vì đoán. Những lần dừng đó là quy trình đang chạy đúng.
