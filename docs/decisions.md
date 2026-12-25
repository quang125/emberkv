# Nhật ký quyết định

Mỗi mục ghi một lần chọn: bối cảnh, phương án, cái được chọn và cái giá. Mục mới thêm ở cuối, theo mẫu trong `process/TEMPLATES.md`. Số kế tiếp nằm trong `docs/STATE.md`.

D-1 đến D-19 được chốt lúc viết gói tài liệu ban đầu (2026-12-24).

## D-1: Ngôn ngữ là Rust

- **Trạng thái:** ĐÃ DUYỆT
- **Bối cảnh:** Cần kiểm soát bố cục bộ nhớ, mô hình mỗi lõi một luồng, bộ đệm căn 4096 byte. Code do agent viết, người không đọc từng dòng.
- **Phương án:** Rust; Go; C++; Zig.
- **Chọn:** Rust. Không có bộ gom rác, và trình biên dịch bắt lỗi bộ nhớ mà agent có thể mắc.
- **Cái giá:** Code dài hơn Go. Một số chỗ phải vòng qua luật mượn.
- **Ảnh hưởng:** toàn bộ.

## D-2: Lõi là máy trạng thái thuần

- **Trạng thái:** ĐÃ DUYỆT
- **Bối cảnh:** Cổng chính là mô phỏng tất định. Muốn vậy lõi không được tự làm I/O.
- **Phương án:** Máy trạng thái "sự kiện vào, hành động ra"; async/await với executor tự viết; Tokio.
- **Chọn:** Máy trạng thái thuần. Trạng thái của mọi thao tác đang chờ nằm lộ ra trong một bảng, soi được khi mô phỏng.
- **Cái giá:** Thao tác nhiều bước phải viết thành enum trạng thái, dài hơn code tuần tự.
- **Ảnh hưởng:** `architecture.md` mục 4; INV-13, INV-14.

## D-3: Vòng lặp io_uring tự viết, mỗi shard một luồng

- **Trạng thái:** ĐÃ DUYỆT
- **Phương án:** io_uring tự viết; epoll; runtime có sẵn.
- **Chọn:** io_uring qua crate `io-uring`. Một ring cho cả socket lẫn file.
- **Cái giá:** Chỉ chạy trên Linux. Phải tự viết phần mạng.
- **Ảnh hưởng:** `architecture.md` mục 16.

## D-4: Thư viện ngoài tối thiểu

- **Trạng thái:** ĐÃ DUYỆT
- **Chọn:** Chỉ `io-uring` và `libc` khi chạy; `libc` chỉ dùng ở `emberkv-uring`. `xxhash-rust` và `crc32c` chỉ để đối chiếu trong test, nằm trong `[dev-dependencies]` của `emberkv-hash`. Băm và checksum tự viết. Phiên bản: `io-uring = "0.7"`; `libc = "0.2"`; `xxhash-rust = { version = "0.8", features = ["xxh64"] }`; `crc32c = "0.6"`.
- **Cái giá:** Tự viết XXH64, CRC32C, bộ sinh số, bộ đo phân vị.
- **Ảnh hưởng:** `architecture.md` mục 2; luật R5.

## D-5: Môi trường là Linux, kernel từ 6.1

- **Trạng thái:** ĐÃ DUYỆT
- **Chọn:** Phát triển và mô phỏng trên WSL2 hoặc Linux. Các phép đo từ chặng 4 đến 8 nên chạy trên Linux trực tiếp trên máy; ở chặng 9 là bắt buộc.
- **Cái giá:** WSL2 đi qua đĩa ảo, nên số đo I/O ở đó không dùng được.

## D-6: Tên dự án là `emberkv`

- **Trạng thái:** ĐÃ DUYỆT
- **Bối cảnh:** Gói ban đầu dùng tên tạm `kholai`. Người đổi tên trước T-0.2, ngày 2026-12-25.
- **Chọn:** Dùng `emberkv` cho tên repo, tiền tố crate (`emberkv-*`, trong code là `emberkv_*`), tên chương trình và đường dẫn. Magic của superblock đổi từ `KHOLAISB` thành `EMBRKVSB`, vẫn đúng 8 byte.
- **Cái giá:** Không có; chưa có code hay dữ liệu nào dùng tên cũ. Đổi tên lần nữa vẫn là một lần tìm và thay, nên làm trước T-0.2.
- **Ảnh hưởng:** Mọi tài liệu trong gói; `formats.md` mục 8.1.

## D-7: Quy trình gọn, viết mới

- **Trạng thái:** ĐÃ DUYỆT
- **Bối cảnh:** Một người, một agent, không có yêu cầu nghiệp vụ.
- **Chọn:** Quy trình ở `process/PROCESS.md`. Nó mượn sáu ý của các framework AI-SDLC nặng và không chép file nào từ bất kỳ framework nào.
- **Cái giá:** Không có truy vết theo yêu cầu nghiệp vụ, không có cổng duyệt tay cho từng việc.

## D-8: Nhóm là một phần của key

- **Trạng thái:** ĐÃ DUYỆT
- **Chọn:** Client ghi nhóm trong từng lệnh. Byte nhóm được đưa vào băm, và ô chỉ mục giữ một bit nhóm. Cùng một chuỗi key ở hai nhóm là hai key khác nhau.
- **Cái giá:** Không chuyển được một key từ nhóm này sang nhóm kia mà không ghi lại.
- **Ảnh hưởng:** `formats.md` mục 2, 4; `protocol.md` mục 2.

## D-9: Chỉ mục cỡ cố định, có bucket tràn

- **Trạng thái:** ĐÃ DUYỆT
- **Bối cảnh:** Bản thiết kế gốc cho chỉ mục lớn dần bằng cách tách trang. Tách trang cần băm đầy đủ của từng ô, mà ô chỉ giữ 16 bit tag. Lấy lại băm nghĩa là đọc bản ghi, tức một lần đọc SSD cho mỗi ô nguội.
- **Phương án:** Tách trang kèm đọc SSD; giữ thêm bit băm trong ô; bảng cỡ cố định.
- **Chọn:** Bảng chính cỡ cố định, một bucket cho mỗi 7 key của `max_keys`, cộng vùng tràn lớn dần. Bộ nhớ của bảng chính chỉ thật sự bị chiếm khi trang được chạm tới.
- **Cái giá:** Đặt `max_keys` quá thấp thì chuỗi tràn dài và chậm. Đổi cỡ bảng cần dựng lại kho. Với băm ngẫu nhiên, khi kho đầy có khoảng 40% bucket chính phải có bucket tràn, nên chỉ mục tốn khoảng 12,9 byte mỗi key chứ không phải 12 như ước lượng ban đầu; ngưỡng của H1 vì thế là 13.
- **Ảnh hưởng:** `formats.md` mục 5; `design.md` mục 7.

## D-10: RAM không chia lớp TTL ở bản đầu

- **Trạng thái:** ĐÃ DUYỆT
- **Chọn:** Vùng mới có một segment đang mở cho mọi TTL. Bản ghi hết hạn trong RAM được gỡ khi bị đọc hoặc khi segment bị đẩy. Dòng cache trên SSD vẫn chia tám lớp.
- **Cái giá:** Bản ghi hết hạn chiếm RAM lâu hơn một chút.
- **Ảnh hưởng:** `architecture.md` mục 8.

## D-11: Checkpoint trước, bộ dọn sau

- **Trạng thái:** ĐÃ DUYỆT
- **Bối cảnh:** Khi chưa có checkpoint, khôi phục chạy lại toàn bộ chuỗi D0. Bộ dọn lại chuyển bản ghi ra khỏi D0 và trả segment D0, làm đứt chuỗi đó.
- **Chọn:** Checkpoint là chặng 6, bộ dọn là chặng 7.
- **Cái giá:** Ở chặng 6, dung lượng nhóm bền chỉ tăng, không thu hồi được.
- **Ảnh hưởng:** `roadmap.md`.

## D-12: Checkpoint toàn phần ở bản đầu

- **Trạng thái:** ĐÃ DUYỆT
- **Phương án:** Chỉ ghi trang đã đổi; ghi toàn bộ chỉ mục mỗi lần.
- **Chọn:** Ghi toàn bộ. Không cần bảng ánh xạ trang, và khôi phục chỉ đọc một chuỗi segment.
- **Cái giá:** Mỗi checkpoint ghi lại cả chỉ mục. Một shard 15 triệu key có chỉ mục khoảng 195 MB trong RAM; checkpoint của nó khoảng 160 MB, vì ô tràn được ghi dồn thành dãy thay vì ghi cả bucket tràn (D-19). Với ngưỡng 2 GiB của D0, lượng ghi thêm vào khoảng 7 đến 8 phần trăm lượng ghi của nhóm bền. Shard càng nhiều key thì tỷ lệ này càng cao; núm chỉnh là ngưỡng D0 giữa hai checkpoint. Khi SSD gần đầy dữ liệu bền, checkpoint chạy vì thiếu chỗ chứ không chờ đủ 2 GiB, và tỷ lệ này lên tới 50 đến 70 phần trăm; vì vậy checkpoint loại đó đòi một số segment `PendingFree` tối thiểu (`architecture.md` mục 12.1). Lượng ghi này được tính vào H4.
- **Ảnh hưởng:** `architecture.md` mục 12; `formats.md` mục 9.

## D-13: Ghi cache gỡ mọi ô cache nguội cùng tag

- **Trạng thái:** ĐÃ DUYỆT
- **Bối cảnh:** Ghi đè một key cache nguội mà không đọc SSD thì không biết ô nào là của key đó. Nếu chỉ gỡ một ô, có thể để sót bản cũ của chính key ấy, và GET sau này trả bản cũ.
- **Chọn:** PUT và DELETE nhóm cache gỡ mọi ô cache nguội cùng tag trong chuỗi bucket.
- **Cái giá:** Thỉnh thoảng một key cache khác bị bỏ oan. Xác suất vào cỡ một phần vạn mỗi lệnh ghi.
- **Ảnh hưởng:** `architecture.md` mục 6.2; INV-3.

## D-14: Giới hạn cỡ và phần đầu bản ghi

- **Trạng thái:** ĐÃ DUYỆT
- **Chọn:** Key tối đa 255 byte, value tối đa 8192 byte, phần đầu bản ghi 32 byte. Với các giới hạn này, một bản ghi chạm tối đa bốn khối, vừa hai bit `span` của ô.
- **Cái giá:** Không lưu được value lớn hơn 8 KiB. Bản ghi rất nhỏ chịu 32 byte phụ phí.
- **Ảnh hưởng:** `formats.md` mục 1, 4, 6.

## D-15: Lỗi ghi và lỗi fsync là lỗi chết

- **Trạng thái:** ĐÃ DUYỆT
- **Bối cảnh:** Sau một lần fsync lỗi, trạng thái của các trang đã ghi là không xác định; thử lại có thể báo thành công giả.
- **Chọn:** `Write` hoặc `Sync` lỗi thì shard phát `Fatal` và dừng.
- **Cái giá:** Một lỗi đĩa thoáng qua cũng làm dừng shard.
- **Ảnh hưởng:** `architecture.md` mục 1, 18.

## D-16: Số epoch trong từng bản ghi

- **Trạng thái:** ĐÃ DUYỆT
- **Bối cảnh:** Sau crash, phía sau đuôi D0 mà khôi phục xác lập có thể còn bản ghi hợp lệ về CRC của một lô chưa được xác nhận. Nếu lần chạy sau ghi đúng số bản ghi lấp vào khoảng trống rồi crash lần nữa, chuỗi LSN liền mạch tới bản ghi còn sót đó. Nó được chạy lại và đè lên dữ liệu đã xác nhận.
- **Phương án:** Chỉ dựa vào CRC và LSN nối tiếp; xoá trắng phần sau đuôi D0 lúc khôi phục; ghi số epoch của lần chạy vào từng bản ghi.
- **Chọn:** Số epoch. Superblock giữ `epoch`. Mỗi lần mở kho thành công, epoch mới được lấy lớn hơn epoch trong superblock và lớn hơn mọi epoch gặp khi chạy lại. Mỗi bản ghi mang `epoch` của lần chạy đã ghi nó. Khi chạy lại D0, một bản ghi chỉ được nhận nếu `epoch` của nó không nhỏ hơn của bản ghi được nhận ngay trước. Cách này không phải ghi gì thêm lúc khôi phục, và chặn được cả trường hợp ổ áp các phần của một lần ghi không theo thứ tự.
- **Cái giá:** 4 byte trong phần đầu của mỗi bản ghi. Mỗi lần mở kho phải ghi và fsync một superblock mang epoch mới trước khi nhận request.
- **Ảnh hưởng:** `formats.md` mục 6, 7.1, 7.6, 8.1, 9.4; `architecture.md` mục 13; INV-11.

## D-17: Bốn mức dự trữ, DELETE bền có phần riêng

- **Trạng thái:** ĐÃ DUYỆT
- **Bối cảnh:** Khi kho đầy, PUT bền, bản ghi xoá của DELETE bền và bản chép của bộ dọn cùng cần segment rỗi. Nếu cả ba lấy chung một phần dự trữ thì PUT dùng hết phần đó: DELETE không còn chỗ ghi bản ghi xoá, bộ dọn không còn segment đích, và kho kẹt ở trạng thái không ghi, không xoá, không dọn được.
- **Phương án:** Một mức dự trữ chung cho mọi dòng bền; bốn mức xếp chồng, mỗi loại việc một mức.
- **Chọn:** Bốn mức xếp chồng, từ dưới lên: `RESERVE_CKPT` (chỉ checkpoint), `RESERVE_CLEAN` (thêm D1, D2 của bộ dọn), `RESERVE_DELETE` (thêm D0; từ mức này trở xuống DELETE bền nhận `ERR_FULL`), `RESERVE_PUT` (từ mức này trở xuống PUT bền nhận `ERR_FULL` và dòng cache không được cấp segment). PUT bị từ chối sớm nhất, nên khi kho đầy vẫn xoá được, dọn được và ghi được checkpoint. Việc nhận hay từ chối một lệnh bền được quyết khi lệnh bắt đầu chạy, trước khi cấp LSN. Trên bốn mức đó là phần đệm tới `LOW_WATER`, 6 phần trăm SSD: bộ dọn và checkpoint phải trả được chỗ trong lúc lệnh bền dùng dần phần đệm này. Hai quy tắc giữ cho PUT bền không bị từ chối khi kho còn rác: bộ dọn tính cả segment `PendingFree` khi quyết có dọn tiếp không, và checkpoint vì thiếu chỗ chạy từ trước khi số rỗi xuống tới `RESERVE_PUT`.
- **Cái giá:** Mỗi shard giữ thêm `RESERVE_CLEAN_SEGS + RESERVE_DELETE_SEGS + RESERVE_PUT_SEGS` segment (8 segment) mà PUT bền không dùng được. DELETE bền có thể nhận `ERR_FULL` khi cả phần của nó cũng cạn.
- **Ảnh hưởng:** `architecture.md` mục 7.2, 9.3, 9.4, 12.1, 14; `formats.md` mục 1; `protocol.md` mục 3; INV-16.

## D-18: Việc nền bỏ qua bản ghi có khoá đang bị giữ

- **Trạng thái:** ĐÃ DUYỆT
- **Bối cảnh:** Một lệnh bền ghi nhớ địa chỉ bản cũ của key lúc xác minh, rồi chờ commit xong mới cài đặt. Một GET nguội ghi nhớ địa chỉ ứng viên trong lúc chờ `Read`. Nếu trong lúc chờ, việc nền (đẩy khỏi RAM, hết hạn hoặc đẩy segment cache, bộ dọn) dời hay gỡ chính ô đó, thì bước cài đặt chèn thêm ô thứ hai hoặc không gỡ được gì, và GET về sau trả bản cũ.
- **Phương án:** Bước cài đặt tìm lại ô của key tại thời điểm cài đặt; việc nền sửa luôn địa chỉ đã ghi nhớ trong thao tác đang chờ; việc nền bỏ qua bản ghi có khoá theo key đang bị giữ.
- **Chọn:** Việc nền bỏ qua. Trong lúc một khoá bị giữ, chỉ thao tác đang giữ khoá được đổi, gỡ hay chuyển các ô thuộc khoá đó. Việc nền quay lại bản ghi ấy sau, và segment chứa nó chưa được giải phóng cho tới lúc đó. Một quy tắc phủ mọi việc nền, và mọi địa chỉ mà thao tác đang chờ ghi nhớ luôn còn đúng khi nó chạy tiếp.
- **Cái giá:** Một segment có thể bị giữ thêm vài `tick`. Đẩy khẩn trong `handle` có thể không giải phóng được segment nào, khi đó lệnh nhận `ERR_FULL`. Mọi đường sửa ô của việc nền phải tra bảng khoá.
- **Ảnh hưởng:** `architecture.md` mục 6.3, 8.3, 8.4, 9.1, 11.2, 11.3, 14.3; INV-24.

## D-19: Checkpoint chụp chỉ mục theo chuỗi bucket

- **Trạng thái:** ĐÃ DUYỆT
- **Bối cảnh:** Checkpoint chép chỉ mục rải qua nhiều `tick` trong khi lệnh vẫn chạy. Nếu vùng tràn được chép theo trang, ở thời điểm khác với trang chính trỏ vào nó, thì một bucket tràn bị gỡ rồi cấp cho chuỗi khác giữa hai lần chép làm chuỗi trong checkpoint đứt. Các ô phía sau chỗ đứt không còn tới được, và key bền cũ biến mất sau khôi phục.
- **Phương án:** Chép vùng tràn theo trang, cấm gỡ bucket tràn trong lúc checkpoint chạy, và kiểm lại mọi liên kết khi nạp; chép mỗi trang chính cùng toàn bộ ô tràn của nó trong một bước, không ghi liên kết.
- **Chọn:** Chép theo chuỗi. Mục của một trang chính ghi số ô tràn của từng chuỗi vào word 7, theo sau là dãy ô tràn của trang đó. Khi nạp, vùng tràn được dựng lại. Mỗi chuỗi nhất quán tại thời điểm chép, nên lập luận theo từng key ở `architecture.md` mục 12.3 đứng vững, và checkpoint không chứa liên kết nào phải kiểm.
- **Cái giá:** Trang trong checkpoint khác bố cục trong RAM ở word 7. Nạp checkpoint phải chèn lại từng ô tràn thay vì chép nguyên vùng tràn. Một bước chép không cắt được giữa một trang và các ô tràn của nó.
- **Ảnh hưởng:** `formats.md` mục 9; `architecture.md` mục 12.3, 13.1; D-12.

## D-20: Nhánh theo chặng và theo việc, không commit thẳng vào `main`

- **Trạng thái:** ĐÃ DUYỆT
- **Ngày:** 2026-12-25
- **Bối cảnh:** `process/PROCESS.md` mục 8 cho mỗi việc commit thẳng vào `main`. Người yêu cầu chia nhánh theo chuẩn git và không đẩy mọi thứ thẳng lên `main`.
- **Phương án:** (A) giữ nguyên, một nhánh `main`; (B) nhánh theo việc, merge thẳng vào `main`; (C) `main` chỉ nhận chặng đã đóng, mỗi chặng một nhánh tích hợp `stage/N`, mỗi việc một nhánh `task/T-N.x` tách từ `stage/N`.
- **Chọn:** C. Mỗi việc làm trên `task/T-N.x`: commit code của việc (vẫn đúng một commit mang tiền tố của việc, luật R7), commit review và commit sửa sau review đều nằm trên nhánh này. Nhánh việc được rebase lên đầu `stage/N` rồi merge `--no-ff` vào `stage/N` khi cổng qua và, nếu việc cần review, khi review `ĐẠT`; giống một pull request. Bug dùng `bug/BUG-n`, quyết định không nằm trong việc nào dùng `decision/D-n`, theo cùng cách. Commit quy trình của chặng (`stage-N: open`, `stage-N: close`, `docs: …`) nằm trên `stage/N`. Đóng chặng: commit `stage-N: close` trên `stage/N`, merge `--no-ff` `stage/N` vào `main`, đặt thẻ `stage-N` trên commit merge. Message của commit merge là `merge <tên nhánh>`, không bắt đầu bằng tiền tố của việc, nên `git log --grep='^T-N.x:'` vẫn chỉ ra commit của việc.
- **Cái giá:** Lịch sử có thêm commit merge. Việc phụ thuộc phải đợi nhánh của việc trước được merge vào `stage/N`, hoặc tách từ nhánh của việc trước rồi rebase lại sau khi việc trước đã merge. Năm commit đầu của repo (từ `docs: import handoff package` tới `T-0.3: fix review …`) đã nằm thẳng trên `main` trước quyết định này; chúng được giữ nguyên vì không sửa lịch sử.
- **Ảnh hưởng:** `process/PROCESS.md` mục 5 ("đóng chặng N", bước 6) và mục 8.

## D-21: Lint lõi là lớp chặn văn bản; phần còn lại do review gánh

- **Trạng thái:** ĐÃ DUYỆT (agent quyết theo uỷ quyền chạy xuyên đêm; có trong danh sách cho người xem lại)
- **Ngày:** 2026-12-25
- **Bối cảnh:** Review T-0.3 lần 4 vẫn `CHẶN` sau ba lần sửa (PROCESS: dừng hỏi người). Lỗ còn lại không bịt được bằng phân tích văn bản: một giá trị kiểu std được phép có thể dẫn tới I/O qua suy luận kiểu (ví dụ `Path::read_dir`, rồi `metadata().modified()`), và macro có thể ghép đường dẫn từ các đối số. Chỉ trình biên dịch mới thấy được những đường đó.
- **Phương án:** (A) dừng chờ người; (B) viết lint trên HIR/MIR (cần thư viện mới hoặc nightly, trái D-4 và R5); (C) giữ lint văn bản chặt nhất có thể và để review gánh phần còn lại.
- **Chọn:** C. `scripts/lint-core.sh` chặn theo **danh sách cho phép**: mọi đường dẫn `std::X` ở mọi vị trí phải có `X` thuộc danh sách module thuần (`STD_ALLOWED` trong script: `collections`, `fmt`, `rc`, `cmp`, `mem`, `ops`, `iter`...; `time` chỉ với `std::time::Duration`); `core::` và `alloc::` không bị giới hạn. Thêm module vào danh sách cần một `D-n`. Script còn chặn import hoặc tái xuất chính `std`, `extern crate`, `path =` trong attribute, định danh `include` ở bất kỳ đâu (hàm thuần tên `include` là dương tính giả được chấp nhận; `include_str!`/`include_bytes!` vẫn được phép vì chỉ nhúng dữ liệu), chữ `unsafe`, các chuỗi của Hợp đồng T-0.3 cộng `RandomState`, và dependency ngoài `emberkv-buf`/`emberkv-hash`. Đường dẫn std ghép trong macro bị chặn nếu tên module không nằm trong danh sách. Sau review lần 9 và 10, script còn chặn các macro in của prelude (`print!`, `println!`, `eprint!`, `eprintln!`, `dbg!` khi theo sau là dấu mở ngoặc), định danh `HashMap`/`HashSet`/`RandomState` ở lượt token, `core::arch` (lệnh đọc đồng hồ và sinh số ngẫu nhiên phần cứng), gốc thư viện nằm ngoài `src/` và build script. Còn để review bằng mắt: `thread_local!`, `env!`/`option_env!`, con trỏ đổi thành số, `core::{arch..}` trong nhóm `use` (gọi được cần `unsafe`, đã bị chặn). Đầu script liệt kê rõ phần không bắt được. Mỗi review của việc chạm `emberkv-core` kiểm thêm R4 bằng mắt: lõi không gọi phương thức nào làm I/O, đọc đồng hồ hay sinh số ngẫu nhiên, kể cả qua kiểu suy luận hay macro. Các lần sửa sau review lần 4 trở đi chỉ tính `CHẶN` cho cách viết bình thường không thuộc hai nhóm trên. Từ review lần 7, lint chuyển từ danh sách cấm sang danh sách cho phép để chấm dứt vòng đuổi theo từng cách viết.
- **Cái giá:** Lint không còn là bằng chứng đủ cho INV-14; review phải gánh phần còn lại. Quy tắc dừng sau ba lần sửa bị vượt một lần cho T-0.3.
- **Ảnh hưởng:** `scripts/lint-core.sh` (chú thích đầu file), `process/PROCESS.md` mục 6 không đổi chữ nhưng các prompt review của việc chạm lõi thêm câu kiểm R4.

## D-22: `Index::insert` báo đầy thay vì panic

- **Trạng thái:** ĐÃ DUYỆT
- **Bối cảnh:** Review lần 2 của T-2.2 thấy `insert` panic khi chuỗi cần thêm bucket tràn mà vùng tràn đã chạm giới hạn và danh sách rỗi trống. PROCESS.md mục 6 cấm panic tới được, mà đường PUT và chạy lại D0 đều tới được nhánh này. Chữ ký `()` ở mục 6.1 không cho báo từ chối.
- **Phương án:** Giữ panic và chứng minh nhánh bất khả đạt từ `max_keys`; cấp trước vùng tràn đủ lớn; cho `insert` trả lỗi.
- **Chọn:** `insert` trả `Result<(), IndexFull>`. Khi trả `Err`, chỉ mục còn nguyên. Bên gọi coi `IndexFull` như hết chỗ: PUT trả `ERR_FULL` mà không để lại tác dụng nào, bằng cách chèn ô với địa chỉ giữ chỗ trước khi ghi segment (`architecture.md` mục 9.2); chạy lại D0 coi đó là lỗi khôi phục (`Fatal`). PUT bền xét chỗ trong chỉ mục trước khi nối; nếu lúc cài đặt mới gặp `IndexFull` (bản ghi đã nằm trong log) thì cũng là `Fatal`, không trả lời.
- **Cái giá:** Một mã lỗi nữa phải xử lý ở mọi chỗ gọi `insert`. PUT phải chèn ô trước khi ghi bản ghi, để chỉ mục đầy thì chưa có gì cần hoàn tác.
- **Ảnh hưởng:** `architecture.md` mục 6.1, 9.2, 13.2; T-2.2, T-2.4.

## D-23: Khung driver tự trả lời cũng tính vào giới hạn gửi dồn

- **Trạng thái:** ĐÃ DUYỆT
- **Bối cảnh:** `architecture.md` mục 16 và `protocol.md` mục 5 quy tắc 4 chỉ tính request "đã đưa vào máy". `HELLO` và khung bị từ chối ở lớp khung do driver tự trả lời, không vào máy. Nếu không tính chúng, một client gửi dồn `HELLO` hay khung hỏng mà không đọc làm bộ đệm gửi của server phình không giới hạn.
- **Phương án:** Chỉ tính request vào máy (đúng chữ tài liệu); tính mọi khung có response, cho tới khi byte cuối của response được ghi.
- **Chọn:** Tính mọi khung có response. Giới hạn chặt hơn: client có tối đa `CONN_PENDING_MAX` khung chờ trả lời không bao giờ bị ngừng đọc, và cận "máy nhận ≤ đã ghi + `CONN_PENDING_MAX`" vẫn giữ.
- **Cái giá:** Client gửi nhiều `HELLO` liền nhau có thể bị ngừng đọc sớm hơn một chút so với chữ cũ.
- **Ảnh hưởng:** `architecture.md` mục 16; `protocol.md` mục 5; T-2.9.

## D-24: `crc` của bản ghi phủ cả `store_id`

- **Trạng thái:** ĐÃ DUYỆT
- **Ngày:** 2026-12-25
- **Bối cảnh:** `crc` cũ chỉ phủ byte của bản ghi, nên ai biết định dạng cũng tạo được một bản ghi hợp lệ và gửi nó trong một value. Khi mở kho, lõi đọc bản ghi ở đầu các khối, và đầu khối có thể nằm giữa value. BUG-1 cho thấy hai hậu quả: kho không mở lại được, và một lệnh chưa ai gửi được chạy lại, đè lên dữ liệu đã xác nhận.
- **Phương án:** (A) Giữ nguyên và coi client là tin cậy. (B) Tìm cách nhận ra byte nằm giữa value lúc duyệt: không làm được khi phần đầu của bản ghi bao ngoài đã mất theo vết rách. (C) Cho `crc` phủ thêm một giá trị mà client không biết. (D) Như C, và phủ thêm địa chỉ của bản ghi.
- **Chọn:** C, với 8 byte thấp của `store_id`, đúng số mà phần đầu segment đã mang. `store_id` lấy từ nguồn ngẫu nhiên của hệ điều hành lúc tạo kho, độc lập với `hash_seed`: không được sinh từ cùng bộ sinh, và không được suy ra từ `hash_seed`, vì `HELLO` gửi `hash_seed` cho client và client suy ra được `store_id` thì BUG-1 quay lại. D làm bộ dọn phải tính lại `crc` cho mỗi bản chép mà chỉ thêm được phần nêu ở mục giới hạn. Trạng thái CRC sau `store_id` được tính một lần cho mỗi kho (`RecordCrc`) và truyền tường minh vào `encode`, `decode`, `set_home`, `walk_segment`, nên mỗi bản ghi không tốn thêm byte CRC nào. `ver` của bản ghi và của superblock giữ nguyên 1, vì chưa có kho nào ngoài test.
- **Điều phải giữ:** `store_id`, và mọi giá trị suy ra từ nó, kể cả `crc` của bản ghi, không được gửi cho client: không có trong `HELLO`, trong `STATS`, trong payload của trả lời lỗi. Đã kiểm lúc quyết định: không chỗ nào gửi, và không lý do `Fatal` nào in nó.
- **Giới hạn:** Phép kiểm này chống trùng hợp và chống client, không chống người đọc được file của kho. Byte chép từ chính file của kho (ví dụ sao lưu file dữ liệu vào chính kho đó) vẫn qua được `crc`. `crc` dài 32 bit, nên mỗi lần đoán mò trúng với xác suất 2^-32.
- **Cái giá:** Đổi định dạng bản ghi: file tạo trước thay đổi này không đọc được. Mọi nơi đọc bản ghi phải có `RecordCrc` của kho trong tay.
- **Ảnh hưởng:** `formats.md` mục 6, 7.6; Hợp đồng T-2.1 ở `stages/stage-2.md`; BUG-1.

## D-25: Log D0 hỏng giữa chừng là `Fatal`, không phải cuối log

- **Trạng thái:** ĐÃ DUYỆT
- **Ngày:** 2026-12-25
- **Bối cảnh:** Review T-3.3 (phát hiện 1) thấy một bit hỏng giữa log làm chuỗi D0 kết thúc ở đó. Shard vẫn sang `Ready`, mọi lệnh đã xác nhận nằm sau mất mà không có báo hiệu nào, rồi `Trim` và các commit mới xoá nốt phần còn đọc được.
- **Phương án:** (A) Giữ nguyên. (B) `Fatal` khi thấy bất kỳ bản ghi nào có `lsn` không nhỏ hơn `want` ở phía sau: báo oan, vì lô rách lỗ chỗ để lại đúng những bản ghi như vậy. (C) `Fatal` khi thấy ranh giới giữa hai lô ở phía sau, tức hai bản ghi `L >= want` và `L + 1` cùng `epoch`, cách nhau bằng phần đệm cuối khối. (D) Ghi vào định dạng mốc bền lúc mở kho và lúc mở segment.
- **Chọn:** C. Lô sau chỉ được nộp sau khi lô trước đã sync (INV-17), nên ranh giới đó chứng minh mọi LSN tới `L` đã bền. Không đổi định dạng, và không thêm I/O ngoài một lần đọc lại khi có dấu hiệu. Segment được đọc lại một lần (nếu chưa) trước khi `Fatal`, nên cũng bắt được lần đọc đầu trả nhầm byte 0. Phép kiểm chạy khi duyệt hết mỗi segment và khi chuỗi kết thúc; `Fatal` ra trước mọi `Write` và `Trim`.
- **Vì sao không báo oan:** Hai bản ghi cùng `epoch` thuộc cùng một lần chạy, vì `epoch` mới luôn lớn hơn `epoch` đã bền trong superblock. Lô rách, lô vắt qua hai segment, crash lúc đang mở, crash đôi và `Trim` không tác dụng chỉ để lại từng lô đơn lẻ chưa bền. Mọi cặp thật khác, kể cả trong byte cũ của một segment dùng lại, có `L < want`. Byte của client không qua được `crc` (D-24); D-25 dựa vào điều này.
- **Giới hạn:** Hai trường hợp vẫn bị coi là cuối log mà không có báo hiệu, và muốn phủ chúng thì phải đổi định dạng (phương án D):
  - Phía sau chỗ hỏng không còn ranh giới lô nào đọc được trong cùng segment và trong segment kế, ví dụ khi chỗ hỏng nằm ở lô cuối hoặc lô áp chót.
  - Mọi lô phía sau kết thúc đúng ở cuối khối, nên không có phần đệm làm dấu.

  Chiều ngược lại, `Fatal` oan chỉ còn có thể xảy ra với byte chép từ chính file của kho (giới hạn của D-24), hoặc khi superblock mới nhất hỏng làm một `epoch` bị dùng lại.
- **Cái giá:** Kho hỏng giữa log không tự mở được nữa; người vận hành phải sửa đĩa hoặc khôi phục từ bản sao. Bản đầu chưa có công cụ cắt log có chủ ý.
- **Ảnh hưởng:** `formats.md` mục 7.6; `architecture.md` mục 13.2, 18.
