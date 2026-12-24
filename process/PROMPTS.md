# Prompt dán sẵn

Mỗi prompt dưới đây dán nguyên văn cho agent viết code. Chỗ trong `<...>` là chỗ cần điền. Agent nào đọc được `AGENTS.md` hoặc `CLAUDE.md` đều dùng được.

Thứ tự dùng trong một chặng: P1, P9, rồi lặp P2 (và P3 nếu việc cần review), cuối cùng P4.

## P0. Lần đầu trên máy mới

Dùng một lần, ngay sau khi giải nén gói này vào một thư mục trống.

```
Thư mục hiện tại chứa một gói tài liệu cho dự án emberkv, chưa có code.

Việc cần làm:
1. Đọc AGENTS.md, process/PROCESS.md, docs/STATE.md, docs/roadmap.md, docs/stages/stage-0.md.
2. In dòng "Đã nạp: ..." liệt kê các file đã đọc.
3. Tóm tắt trong tối đa 10 dòng: dự án xây cái gì, quy trình làm việc ra sao, chặng 0 gồm những việc nào.
4. Liệt kê mọi điều trong các file trên mà bạn thấy thiếu hoặc mâu thuẫn. Chưa sửa gì. Sau khi tôi trả lời, ghi các câu hỏi còn mở vào docs/STATE.md mục "Câu hỏi mở" trong T-0.1.
5. Kiểm môi trường theo mục "Kiểm môi trường" của stage-0.md và báo kết quả từng lệnh. Thiếu gì thì báo tôi, không tự cài.

Chưa tạo file nào, chưa chạy git init. Chờ tôi trả lời rồi mới làm T-0.1.
```

## P1. Mở chặng

```
Mở chặng <N>.

Làm đúng mục 5 "mở chặng N" trong process/PROCESS.md:
- So docs/stages/stage-<N>.md với code đang có.
- Viết phần bổ sung vào docs/stages/stage-<N>.md dưới dạng đề xuất: chỗ spec không còn khớp code, chỗ spec thiếu. Nếu N >= 4: thêm "Chạm file" và "Hợp đồng" cho từng việc. Trạng thái spec vẫn là NHÁP.
- Liệt kê câu hỏi cần tôi quyết.

Không viết code. Chưa commit gì.
```

## P2. Làm một việc

```
Làm <T-N.x>.

Theo vòng lặp 4.2 trong process/PROCESS.md. Nhắc lại ba điều:
- Viết test trước, cho từng tiêu chí nghiệm thu của việc.
- Chỉ chạm các file mà việc liệt kê và các file trong danh sách "Luôn thuộc phạm vi của mọi việc" của AGENTS.md. Cần chạm file khác thì dừng và hỏi.
- Kết thúc bằng: kết quả scripts/check.sh, kết quả scripts/sim.sh quick, hash commit, và danh sách điều lệch spec (hoặc ghi "không có"). Lệch spec được báo ở đây chỉ gồm hai loại nêu ở cuối mục 6 của process/PROCESS.md. Mọi lệch khác phải dừng trước khi commit.

Việc thuộc chặng 0 thì theo thêm mục "Ngoại lệ của chặng 0" trong docs/stages/stage-0.md.
Nếu việc quá lớn cho một phiên, dừng lại và đề xuất cách tách. Không tự tách.
```

## P3. Review bằng mắt mới

Chạy trong một phiên mới. Không dùng lại phiên đã viết việc đó.

```
Review <T-N.x>. Bạn là người soát, không phải người viết. Không sửa code.

Làm đúng mục 5 "review T-N.x" trong process/PROCESS.md:
1. Đọc AGENTS.md, spec của việc trong docs/stages/stage-<N>.md, và các bất biến INV mà việc ghi là có liên quan.
2. Tìm commit của việc: git log --oneline --grep='^<T-N.x>:'. Xem diff của từng commit bằng git show. Nếu đây là lần review lại, chỉ xem các commit có sau lần review trước.
3. Chạy lại scripts/check.sh và scripts/sim.sh quick.
4. Viết docs/reports/review-<T-N.x>.md theo mẫu trong process/TEMPLATES.md.
5. Cập nhật dòng của việc trong docs/STATE.md: kết luận ĐẠT thì chuyển sang DONE, có CHẶN thì chuyển về DOING. Commit hai file đó với message "review <T-N.x>: ĐẠT" hoặc "review <T-N.x>: CHẶN".

Bạn chỉ được sửa đúng hai file: báo cáo review và dòng của việc trong docs/STATE.md.

Tìm theo thứ tự ưu tiên:
a. Code làm sai một bất biến, hoặc có đường chạy mà bất biến không được kiểm.
b. Tiêu chí nghiệm thu chưa có test, hoặc test không thật sự kiểm điều nó nói.
c. Code lệch docs/architecture.md hoặc docs/formats.md mà không có D-n.
d. Dữ liệu từ đĩa hoặc từ mạng được tin mà không kiểm (độ dài, checksum, tràn số).
e. Chỗ phá tính tất định của lõi.

Mỗi phát hiện ghi: mức (CHẶN, NÊN SỬA, GHI CHÚ), file và dòng, vì sao sai, cách tái hiện.
Nếu không tìm thấy gì ở mức CHẶN, nói rõ bạn đã kiểm những gì.
```

## P4. Đóng chặng

```
Đóng chặng <N>.

Làm đúng mục 5 "đóng chặng N" trong process/PROCESS.md:
- Chạy scripts/check.sh, scripts/sim.sh full, scripts/mutants.sh all (từ chặng 2), và các phép đo ghi trong spec chặng. Lệnh chạy lâu thì chạy nền và đọc log.
- So code với docs/architecture.md, docs/formats.md, docs/protocol.md. Liệt kê chỗ lệch chưa có D-n.
- Ghi cho mỗi giả thuyết của chặng một kết quả: ĐẠT, TRƯỢT, hoặc CHƯA KẾT LUẬN kèm lý do. Không đổi ngưỡng.
- Viết docs/reports/stage-<N>-close.md theo mẫu.

Trong báo cáo, mục "File lõi nên đọc lại" phải liệt kê tối đa 5 file, kèm một câu về điều cần hiểu ở mỗi file.
Chưa cập nhật STATE.md và roadmap.md, chưa commit, chưa đặt thẻ khi tôi chưa xác nhận.
```

## P5. Báo bug

```
Báo bug: <mô tả hiện tượng, seed hoặc lệnh tái hiện nếu có>. Mức: <CHẶN | THƯỜNG>.

Làm đúng mục 5 "báo bug" trong process/PROCESS.md.
Viết test tái hiện trước và cho tôi thấy nó trượt. Sau đó mới tìm nguyên nhân và sửa.
Ghi rõ bất biến INV nào bị vi phạm. Nếu không bất biến nào phủ lỗi này, đề xuất một bất biến mới bằng D-n.
```

## P6. Đề xuất đổi thiết kế

```
Đề xuất đổi: <điều muốn đổi và lý do>.

Viết một mục D-n trong docs/decisions.md ở trạng thái ĐỀ XUẤT theo mẫu. Phải có:
- ít nhất hai phương án, kể cả phương án "giữ nguyên";
- cái giá của phương án được đề nghị;
- tài liệu, bất biến và việc nào bị ảnh hưởng.

Chưa sửa code hay tài liệu nào khác khi tôi chưa duyệt.
```

## P7. Tiếp tục sau khi mất ngữ cảnh

Dùng khi mở phiên mới giữa chừng, hoặc khi agent có vẻ quên luật.

```
Tiếp tục.

Trước hết nạp lại theo mục "Trước khi sửa bất cứ file nào" của AGENTS.md và in dòng "Đã nạp: ...".
Sau đó chạy git status và git log -5 --oneline, đối chiếu với docs/STATE.md, và báo:
- việc nào đang DOING,
- trong thư mục làm việc có thay đổi nào chưa commit không,
- bước kế tiếp là gì.

Nếu STATE.md và git không khớp nhau, dừng lại và hỏi tôi.
Khớp nghĩa là: việc DOING (nếu có) là việc duy nhất có thay đổi chưa commit; mọi việc REVIEW hoặc DONE đều có commit mang tiền tố của nó (kiểm bằng git log --oneline --grep='^<T-N.x>:'). Riêng T-0.1 không có commit riêng.
```

## P8. Giảng lại phần lõi

Dùng khi đóng chặng, để người hiểu code chứ không chỉ thấy cổng xanh.

```
Giảng cho tôi <đường ghi nhóm bền | đường đọc nguội | khôi phục sau crash | bộ dọn | ...> theo đúng code hiện tại.

Yêu cầu:
- Đi theo một request cụ thể từ lúc vào tới lúc trả lời, từng bước một.
- Mỗi bước ghi file và tên hàm, và trạng thái nào bị đổi.
- Chỉ ra chỗ nào bảo vệ bất biến nào (ghi ID).
- Chỉ ra chỗ code khác docs/architecture.md, nếu có.
- Không sửa gì.
```

## P9. Duyệt spec chặng

Dùng sau P1, khi đã đọc phần đề xuất và có câu trả lời cho các câu hỏi của agent.

```
Duyệt spec chặng <N>.

Câu trả lời của tôi: <trả lời từng câu hỏi; ghi rõ đề xuất nào không được nhận>.

Làm đúng mục 5 "duyệt spec chặng N" trong process/PROCESS.md:
- Áp các câu trả lời của tôi vào docs/stages/stage-<N>.md.
- Đặt dòng trạng thái của spec thành "Trạng thái spec: ĐÃ DUYỆT".
- Trong docs/STATE.md: đặt chặng đang mở là <N>, ghi danh sách việc của chặng, tất cả ở TODO.
- Commit với message "stage-<N>: open".

Chưa làm việc nào của chặng.
```

## P10. Soát báo cáo đo

Chạy trong một phiên mới. Không dùng lại phiên đã viết báo cáo.

```
Soát báo cáo đo <đường dẫn báo cáo, ví dụ docs/reports/final.md>. Bạn là người soát, không phải người viết.

1. Đọc báo cáo và các file kết quả trong docs/reports/raw/ mà nó dựa vào.
2. Với mỗi câu kết luận, kiểm ba điều:
   a. Câu đó có số đứng sau.
   b. Số đó truy được về một file trong docs/reports/raw/.
   c. Câu đó không mạnh hơn số của nó.
3. Viết nhận xét cho từng câu không đạt: trích câu, nêu điều nào trong ba điều trên không đạt, và vì sao.

Không sửa báo cáo, không sửa file nào. Chỉ viết nhận xét trong câu trả lời.
Nếu mọi câu đều đạt, nói rõ bạn đã kiểm những câu nào.
```
