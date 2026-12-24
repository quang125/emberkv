# Quy trình làm việc

Quy trình này dành cho một người làm cùng một agent viết code. Nó giữ sáu ý của các framework AI-SDLC nặng và bỏ phần còn lại.

| Ý giữ lại | Dạng dùng ở đây |
|---|---|
| File luật mỏng, tài liệu dày nạp theo nhu cầu | `AGENTS.md` ngắn; tài liệu trong `docs/` chỉ nạp khi việc cần |
| Luật và bất biến có ID ổn định | `R1` đến `R12`, `INV-n`, `T-N.x`, `D-n`, `BUG-n`, `H1` đến `H8` |
| Agent phán đoán, máy kiểm chứng | Cổng là script: build, lint, test, mô phỏng |
| Kiểm bằng mắt mới | Phiên review tách khỏi phiên viết |
| Mọi thay đổi có nguồn gốc | Luật R1 |
| Lệch thì ghi lại, không giấu | Luật R2 và nhật ký quyết định |

Không có: PRD, user story, sprint, duyệt tay từng việc, vai PM hay QA.

## 1. Vai trò

| Ai | Làm gì | Không làm gì |
|---|---|---|
| Người | Mở và đóng chặng. Duyệt spec chặng. Duyệt quyết định `D-n`. Đọc lại phần lõi khi đóng chặng. | Không cần đọc từng dòng code. |
| Agent viết | Làm từng việc `T-N.x`: code, test, cập nhật `STATE.md`. | Không tự mở chặng, không tự duyệt `D-n`, không review việc của chính mình. |
| Agent review | Phiên mới. So diff với spec và bất biến, viết báo cáo, ghi kết luận vào dòng của việc trong `STATE.md`. | Không sửa code. Không sửa file nào ngoài hai file đó. |
| Máy | Chạy cổng. Kết quả của máy thắng mọi lời khẳng định. | |

## 2. File và ID

| File | Chứa gì | Đổi khi nào |
|---|---|---|
| `AGENTS.md` | Luật luôn nạp | Chỉ khi người yêu cầu |
| `docs/STATE.md` | Chặng đang mở, trạng thái việc, bug, câu hỏi mở, bộ đếm ID | Cuối mỗi việc, và ở mỗi bước quy trình do người ra lệnh |
| `docs/design.md` | Thiết kế tổng thể và lý do | Khi có `D-n` đổi hướng |
| `docs/architecture.md`, `formats.md`, `protocol.md`, `sim.md` | Thiết kế chi tiết | Cùng commit với code làm lệch nó, sau khi `D-n` được duyệt |
| `docs/invariants.md` | Bất biến `INV-n` và test kiểm nó | Khi thêm test hoặc thêm bất biến |
| `docs/decisions.md` | Nhật ký `D-n` | Mỗi lần chọn khác tài liệu |
| `docs/roadmap.md` | Thứ tự chặng, cổng, giả thuyết | Khi đóng chặng |
| `docs/stages/stage-N.md` | Spec và danh sách việc của chặng N | Khi mở chặng N, khi tách việc, và khi người đồng ý sửa spec (mục 10) |
| `docs/bugs/BUG-n.md` | Một bug | Khi mở và khi đóng bug |
| `docs/reports/stage-N-close.md` | Báo cáo đóng chặng | Khi đóng chặng |
| `docs/reports/review-T-N.x.md` | Báo cáo review | Sau mỗi review |

ID không bao giờ đổi và không dùng lại. Số kế tiếp của `BUG` và `D` nằm trong `docs/STATE.md`. ID của luật và của giả thuyết viết không gạch nối: `R1` đến `R12`, `H1` đến `H8`.

## 3. Cổng

Cổng là lệnh. Agent chạy lệnh, dán phần cuối của kết quả vào câu trả lời, và không tự kết luận thay cho lệnh.

| Cổng | Lệnh | Gồm | Khi nào |
|---|---|---|---|
| Kiểm nhanh | `scripts/check.sh` | `cargo fmt --check`, `cargo clippy -D warnings`, `cargo test --workspace`, `scripts/lint-core.sh` | Trước mỗi commit |
| Mô phỏng nhanh | `scripts/sim.sh quick` | 200 seed của kịch bản mặc định, có tiêm lỗi, rồi mọi seed trong `regressions.txt` | Trước mỗi commit, từ chặng 0 (ở chặng 0 chỉ chạy `--regressions`) |
| Mô phỏng đủ | `scripts/sim.sh full` | Mọi dòng `sim-full` ở mục "Cổng chặng" của spec chặng đang mở, rồi mọi seed trong `regressions.txt` | Khi đóng chặng |
| Lỗi cấy | `scripts/mutants.sh <T-N.x>` hoặc `scripts/mutants.sh all` | Áp từng file vá lỗi cấy lên một bản sao tạm của repo, rồi chạy mô phỏng. Mô phỏng phải bắt được từng lỗi | Ở việc tạo lỗi cấy; `all` khi đóng chặng. Từ chặng 2 |
| Đo | `scripts/bench.sh <tên>` | Phép đo của giả thuyết `Hn` | Khi đóng chặng có giả thuyết |

Hợp đồng của `scripts/sim.sh` nằm ở `docs/sim.md` mục 7. Hợp đồng của lỗi cấy và của `scripts/mutants.sh` nằm ở `docs/sim.md` mục 10.

Quy tắc của cổng:

- Cổng trượt thì sửa nguyên nhân. Không sửa cổng.
- Một test bị coi là sai thì phải có `D-n` trước khi đổi nó. Riêng khi cái sai nằm ở tiêu chí nghiệm thu của spec thì theo mục 10.3.
- Seed làm mô phỏng trượt được chép vào `crates/emberkv-sim/regressions.txt` và ở lại đó mãi. Agent chép seed trong commit sửa lỗi. Seed của kịch bản `toy-*` và của lỗi cấy không được đưa vào file này.
- Kết quả đo ghi kèm cấu hình máy, lệnh đã chạy và commit.
- `scripts/bench.sh` chỉ in số đo được, không tự so với ngưỡng. Việc so với ngưỡng nằm ở báo cáo đóng chặng (mục 5).
- Cổng chạy lâu được chạy nền (mục 10.4).

## 4. Vòng lặp

### 4.1 Vòng lặp của một chặng

1. **Mở chặng.** Người nói "mở chặng N". Agent so spec chặng với code đang có, viết phần bổ sung vào spec dưới dạng đề xuất, và hỏi mọi điểm chưa rõ. Người trả lời rồi nói "duyệt spec chặng N". Agent áp câu trả lời, đặt spec là `ĐÃ DUYỆT`, ghi chặng và danh sách việc vào `STATE.md`.
2. **Làm từng việc.** Theo vòng lặp ở 4.2, đúng thứ tự trong spec trừ khi spec ghi được làm song song.
3. **Review.** Mỗi việc có nhãn `**Review:** bắt buộc` trong spec phải qua một phiên review mới trước khi sang `DONE`. Việc phụ thuộc nó chỉ bắt đầu sau đó.
4. **Đóng chặng.** Người nói "đóng chặng N". Agent chạy mô phỏng đủ, chạy lại lỗi cấy, chạy phép đo của chặng, và viết `docs/reports/stage-N-close.md`.
5. **Người đọc lại.** Người đọc báo cáo và các file lõi mà báo cáo liệt kê. Hiểu được thì chặng mới đóng.

### 4.2 Vòng lặp của một việc

1. Nạp theo `AGENTS.md`. In dòng `Đã nạp: ...`.
2. Đổi trạng thái việc sang `DOING` trong `STATE.md`.
3. Viết test trước cho các tiêu chí nghiệm thu của việc. Test phải trượt vì chưa có code.
4. Viết code cho tới khi test qua.
5. Chạy `scripts/check.sh` và `scripts/sim.sh quick`.
6. Tự soát theo danh sách ở mục 6.
7. Ghi trạng thái mới của việc vào `STATE.md`: `REVIEW` nếu việc cần review, ngược lại `DONE`. Rồi commit theo luật R7. Trạng thái mới nằm ngay trong commit của việc.
8. Báo cáo ngắn: đã làm gì, cổng ra sao, điều gì lệch spec (nếu có).

Phạm vi file của một việc là mục "Chạm file" của nó cộng danh sách "Luôn thuộc phạm vi của mọi việc" ở `AGENTS.md`. Cần sửa file ngoài hai nơi đó thì dừng và hỏi.

`STATE.md` không ghi hash. Commit của một việc tra bằng `git log --oneline --grep='^T-N.x:'`.

"Lệch spec" được phép báo ở bước 8 chỉ gồm hai loại nêu ở cuối mục 6. Mọi lệch khác phải dừng trước khi commit.

Việc quá lớn cho một phiên thì dừng ở bước 2 và đề xuất cách tách. Không tự tách. Thủ tục tách ở mục 10.1.

Các việc đầu của chặng 0 chạy khi chưa có cổng. Ngoại lệ của chúng ghi ở `docs/stages/stage-0.md`, mục "Ngoại lệ của chặng 0".

## 5. Lệnh của người, chi tiết

### "mở chặng N"

1. Kiểm `STATE.md`: chặng trước phải đã đóng.
2. Đọc `docs/stages/stage-N.md` và các mục tài liệu nó trỏ tới.
3. Đọc code hiện có ở các crate mà chặng sẽ chạm.
4. Viết phần bổ sung vào `docs/stages/stage-N.md` dưới dạng đề xuất: sửa chỗ spec không còn khớp code, thêm chỗ spec thiếu. Spec có đề xuất chưa duyệt thì dòng trạng thái của nó ghi `NHÁP`. Chưa commit; người xem đề xuất bằng `git diff docs/stages/stage-N.md`.
5. Liệt kê câu hỏi cần người quyết. Không viết code. Chờ người trả lời.

Từ chặng 4 trở đi, spec trong gói ban đầu mới ở mức "làm gì và nghiệm thu thế nào". Ở bước 4, agent phải viết thêm cho mỗi việc hai mục "Chạm file" và "Hợp đồng". Tiêu chí nghiệm thu đã có sẵn trong spec.

### "duyệt spec chặng N"

Dùng sau khi người đã trả lời các câu hỏi của bước mở chặng.

1. Áp các câu trả lời của người vào `docs/stages/stage-N.md`.
2. Đặt dòng trạng thái của spec thành "Trạng thái spec: ĐÃ DUYỆT".
3. Trong `STATE.md`: đặt ô "Chặng đang mở" là N, ghi danh sách việc của chặng, tất cả ở `TODO`.
4. Commit `stage-N: open`.

### "làm T-N.x"

Theo vòng lặp 4.2. Chỉ một việc mỗi lần.

### "review T-N.x"

Chạy trong một phiên mới, không dùng lại phiên đã viết việc đó.

1. Đọc spec của việc, các bất biến nó chạm, và diff của commit. Tìm commit bằng `git log --oneline --grep='^T-N.x:'`.
2. Chạy lại cổng: `scripts/check.sh` và `scripts/sim.sh quick`. Việc của chặng 0 theo mục "Ngoại lệ của chặng 0" ở spec chặng đó.
3. Viết `docs/reports/review-T-N.x.md` theo mẫu trong `process/TEMPLATES.md`. Mỗi phát hiện ghi mức: `CHẶN`, `NÊN SỬA`, `GHI CHÚ`.
4. Cập nhật dòng của việc trong `docs/STATE.md`. Kết luận ĐẠT: chuyển việc sang `DONE`. Có `CHẶN`: chuyển về `DOING`.
5. Commit hai file đó với message `review T-N.x: ĐẠT` hoặc `review T-N.x: CHẶN`.

Phiên review được sửa đúng hai file: báo cáo `docs/reports/review-T-N.x.md` và dòng của việc trong `docs/STATE.md`. Không sửa code.

Sửa sau review: phiên viết sửa các phát hiện `CHẶN`, commit `T-N.x: fix review <summary>`, và chuyển việc về `REVIEW` trong commit đó. Việc được review lại, chỉ trên diff mới. Lần review lại ghi tiếp vào cùng file báo cáo.

`NÊN SỬA`: người quyết sửa ngay hay ghi vào cột Ghi chú của việc; không chặn `DONE`. Sửa ngay thì cũng commit `T-N.x: fix review <summary>` và việc được review lại như trên.

### "đóng chặng N"

1. Kiểm mọi việc của chặng đều `DONE` hoặc `ĐÃ TÁCH`, không còn bug mức `CHẶN`.
2. Chạy `scripts/check.sh`, `scripts/sim.sh full`, `scripts/mutants.sh all` (từ chặng 2), và phép đo của chặng. Lệnh chạy lâu thì theo mục 10.4.
3. So code với tài liệu chi tiết. Chỗ nào lệch mà chưa có `D-n` thì liệt kê.
4. Ghi cho mỗi giả thuyết của chặng một trong ba kết quả: `ĐẠT`, `TRƯỢT`, `CHƯA KẾT LUẬN` (kèm lý do).
5. Viết `docs/reports/stage-N-close.md` theo mẫu.
6. Chờ người xác nhận. Sau đó cập nhật `STATE.md` (ô "Chặng đã đóng"), thêm dòng vào `docs/roadmap.md` mục 6, commit `stage-N: close` trên `stage/N`, merge `--no-ff` `stage/N` vào `main`, và đặt thẻ `stage-N` trên commit merge đó (mục 8, D-20).

`TRƯỢT` và `CHƯA KẾT LUẬN` không chặn việc đóng chặng. Người ghi quyết định vào báo cáo đóng chặng: chấp nhận, hoặc mở `D-n`. Không đổi ngưỡng sau khi đã thấy số.

File vá lỗi cấy không còn áp được thì làm mới nó, giữ nguyên ý của lỗi. Thay đổi đó nằm trong commit `stage-N: close`.

### "báo bug ..."

1. Lấy số `BUG` kế tiếp trong `STATE.md` và tăng bộ đếm. Tạo `docs/bugs/BUG-n.md` theo mẫu. Ghi bug vào mục "Bug đang mở" của `STATE.md`. Mức `CHẶN` hay `THƯỜNG` do người đặt.
2. Viết test tái hiện. Test phải trượt.
3. Tìm nguyên nhân gốc. Ghi bất biến nào bị vi phạm.
4. Sửa. Chạy cổng. Đổi trạng thái bug sang `ĐÃ SỬA` và gỡ nó khỏi mục "Bug đang mở". Commit với message `BUG-n: <summary>`, gồm cả test tái hiện.

Bug do agent tự thấy thì theo mục 10.2.

### "đề xuất đổi ..."

Xem mục 7.

### "tiếp tục"

Đọc `STATE.md`, rồi chọn theo thứ tự:

- Có việc `DOING` thì làm tiếp việc đó. Việc bị review trả về thì đọc `docs/reports/review-T-N.x.md` trước. Có hai việc `DOING` thì sửa việc bị review trả về trước.
- Không có việc `DOING` thì lấy việc `TODO` đầu tiên. Nếu việc `TODO` đầu tiên phụ thuộc một việc còn ở `REVIEW` thì dừng và nhắc người chạy P3.
- Không còn việc `TODO` mà còn việc ở `REVIEW` thì nhắc người chạy P3.
- Mọi việc đã `DONE` thì báo người rằng chặng sẵn sàng đóng.

## 6. Danh sách tự soát trước khi commit

- Mọi tiêu chí nghiệm thu của việc đều có test tương ứng, hoặc có lệnh đã chạy theo quy tắc code chung ở dưới.
- Mọi file đã sửa nằm trong "Chạm file" của việc hoặc trong danh sách "Luôn thuộc phạm vi của mọi việc" ở `AGENTS.md`.
- Không có `unwrap()`, `expect()` hay `panic!` trên đường xử lý dữ liệu từ đĩa hoặc từ mạng. Dữ liệu ngoài luôn có thể sai.
- Không có số ma thuật. Mỗi hằng số có tên và khai báo đúng một lần (`docs/formats.md` mục 1).
- Mọi phép cộng, nhân trên độ dài và offset dùng phép toán có kiểm tràn.
- Không còn `TODO` hay `FIXME` mà không kèm ID việc.
- Không còn dòng `#[allow(dead_code)]` nào mang ID của chính việc này.
- `emberkv-core` không phụ thuộc thứ bị cấm ở luật R4.
- Tài liệu nào bị code làm lệch thì đã được sửa trong cùng commit, và có `D-n`.
- `STATE.md` đã ghi trạng thái mới của việc.

Quy tắc code chung, áp cho mọi việc:

- Mọi hàm và kiểu nêu trong "Hợp đồng" của một crate thư viện là `pub`, trong module `pub`. Mục chưa có nơi dùng vì việc dùng nó đến sau mà vẫn bị cảnh báo thì gắn `#[allow(dead_code)] // T-N.y`, với T-N.y là việc sẽ dùng nó; việc đó phải gỡ dòng này.
- Thêm `is_empty`, `Default`, `Debug`, `Clone`, `Copy`, `PartialEq`, `Eq`, `Ord` cho kiểu trong hợp đồng để qua clippy hoặc để viết test không tính là lệch spec.
- Tiêu chí dạng "N seed qua" và tiêu chí đo chạy bằng lệnh (`emberkv-sim --seeds 0..N --scenario …`, `scripts/bench.sh …`), không viết thành `cargo test`. Dòng cuối của lệnh được dán vào báo cáo việc.
- Comment tiếng Việt trong các khối "Hợp đồng" là lời giải thích của spec; khi chép vào code thì viết lại bằng tiếng Anh (luật R10).
- "Lệch spec" được phép báo sau khi làm chỉ gồm hai loại ở hai gạch đầu dòng đầu tiên của danh sách này. Mọi lệch khác phải dừng trước khi commit.

## 7. Khi cần làm khác tài liệu

Tài liệu sẽ có chỗ sai. Khi gặp, không lặng lẽ làm khác, cũng không cố làm theo điều sai.

1. Dừng việc đang làm.
2. Viết một mục `D-n` trong `docs/decisions.md` ở trạng thái `ĐỀ XUẤT`: bối cảnh, phương án, phương án được đề nghị, cái giá, tài liệu và bất biến bị ảnh hưởng.
3. Hỏi người. Chờ.
4. Được duyệt thì đổi trạng thái sang `ĐÃ DUYỆT`, sửa tài liệu bị ảnh hưởng, rồi làm tiếp. Bị bác thì đổi sang `BÁC` và làm theo tài liệu.

Thay đổi theo một `D-n` đã duyệt nằm trong commit của việc đang làm. Khi nó không nằm trong một việc thì commit riêng với tiền tố `D-n:`.

Bốn loại thay đổi luôn cần `D-n`, kể cả khi nhỏ: định dạng trên đĩa, giao thức mạng, một bất biến, và thư viện ngoài.

Sửa spec chặng mà không chạm bốn loại đó thì không cần `D-n`. Thủ tục ở mục 10.3.

## 8. Git

Theo D-20:

- `main` chỉ nhận chặng đã đóng: mỗi chặng một commit merge `--no-ff` từ `stage/N`. Không commit thẳng vào `main`.
- Mỗi chặng có một nhánh tích hợp `stage/N`, tách từ `main` khi mở chặng. Commit quy trình của chặng (`stage-N: open`, `stage-N: close`, `docs: …`) nằm trên `stage/N`.
- Mỗi việc làm trên nhánh `task/T-N.x` tách từ `stage/N`. Nhánh này chứa commit code của việc (một commit, luật R7), commit review và commit sửa sau review. Khi cổng qua và, nếu việc cần review, review `ĐẠT`, nhánh việc được rebase lên đầu `stage/N` rồi merge `--no-ff` vào `stage/N` với message `merge task/T-N.x`.
- Bug làm trên `bug/BUG-n`, quyết định không nằm trong việc nào làm trên `decision/D-n`, merge vào `stage/N` theo cùng cách.
- Tiền tố của mọi loại commit theo bảng ở luật R7 trong `AGENTS.md`. Message của commit merge không bắt đầu bằng tiền tố của việc.
- Không `git push --force`, không sửa lịch sử của `main` và `stage/N`, không xoá nhánh khi chưa hỏi. Rebase chỉ dùng cho nhánh việc chưa merge.
- Thẻ `stage-N` do agent đặt trên commit merge `stage/N` vào `main`.
- Không commit file sinh ra khi build, file dữ liệu thử, hay file trace tải về. `.gitignore` lo việc này từ chặng 0. `Cargo.lock` được commit.

## 9. Điều quy trình này cố ý không có

- Không có bước duyệt tay cho từng việc. Cổng máy thay cho nó.
- Không có tài liệu yêu cầu nghiệp vụ. "Yêu cầu" là `docs/design.md` cùng các giả thuyết `H1` đến `H8`.
- Không có nhiều vai agent. Chỉ có phiên viết và phiên review.

## 10. Năm tình huống ngoài vòng lặp

Năm tình huống sau nằm ngoài hai vòng lặp ở mục 4. Mỗi tình huống có một lối ra cố định.

### 10.1 Tách việc

Việc quá lớn cho một phiên thì agent dừng và đề xuất cách tách (mục 4.2). Sau khi người đồng ý:

- Agent sửa spec và `STATE.md` trong một commit `stage-N: split T-N.x`.
- Việc mới mang số kế tiếp chưa dùng của chặng.
- ID cũ ghi `ĐÃ TÁCH`. Trong `STATE.md` đó là trạng thái của dòng cũ. Trong spec, mục của ID cũ chỉ còn một dòng ghi nó đã tách thành những việc nào.
- Mọi chỗ trong spec trỏ tới ID cũ (dòng "Phụ thuộc", dòng "Review … đạt" của cổng chặng) được sửa sang ID mới trong cùng commit.

### 10.2 Bug do agent tự thấy

Cổng trượt vì code ngoài phạm vi của việc đang làm thì agent không sửa lặng lẽ. Agent tự mở `BUG-n` theo mục 5 "báo bug", viết test tái hiện, rồi dừng chờ người xác nhận mức `CHẶN` hay `THƯỜNG`. Sau khi người xác nhận, agent làm tiếp từ bước 3 của "báo bug". Việc đang làm giữ nguyên ở `DOING`.

### 10.3 Sửa spec giữa chặng

Spec chặng có chỗ thiếu hoặc sai, ví dụ thiếu một file trong "Chạm file" hoặc một nghiệm thu sai. Người đồng ý cách sửa trong chat. Agent ghi câu hỏi kèm câu trả lời vào mục "Câu hỏi mở" của `STATE.md`, sửa spec, và commit `docs: <summary>`. Không cần `D-n`, trừ bốn loại ở mục 7.

### 10.4 Cổng chạy lâu

`scripts/sim.sh full`, phép đo 24 giờ và việc nạp 80 GB chạy lâu hơn một lần gọi lệnh của agent. Chúng được chạy nền. `scripts/sim.sh full` ghi log vào `target/sim-full.log` và in tiến độ sau mỗi 1 000 seed. Agent đọc log, hoặc người chạy và dán 20 dòng cuối.

### 10.5 Cổng không qua sau ba lần sửa

Agent ghi tóm tắt ba lần thử vào cột Ghi chú của việc trong `STATE.md`, giữ thay đổi chưa commit, rồi dừng và hỏi người.
