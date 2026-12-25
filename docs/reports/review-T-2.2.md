# Review T-2.2

- **Commit:** `e3167d404f5f0e617ed9a2300e971829f9977a88`
- **Cổng chạy lại:** `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` và `scripts/lint-core.sh` đều qua. Workspace có 73 test đạt, trong đó có 24 test chỉ mục. Lint in `LINT OK`.
- **Kết luận:** CHẶN

## Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | CHẶN | [index.rs:166](crates/emberkv-core/src/index.rs:166) | `Bucket` rộng 64 byte nhưng 4 byte cuối là vùng đệm. `formats.md` mục 5 yêu cầu 32 bit cao của word 7 luôn bằng 0. Hợp đồng và nghiệm thu 3 còn yêu cầu bucket rỗi có đủ 64 byte bằng 0. `is_zero()` và test hiện tại chỉ so sánh các trường. | Trên bản sao, chạy `RUSTC_BOOTSTRAP=1 cargo rustc -p emberkv-core -- -Zprint-type-sizes` để thấy 56 byte slot, 4 byte `next` và 4 byte đệm. LLVM IR của `release` cho thấy `Bucket::ZERO` có 60 byte bằng 0 và 4 byte `undef`. |
| 2 | CHẶN | [index.rs:1292](crates/emberkv-core/src/index.rs:1292) | Test mô hình chưa chứng minh nghiệm thu 6. Nó so toàn bộ nội dung mỗi 4.096 vòng, sau `remove_where` và ở cuối. Một triệu vòng lặp cũng chưa đủ một triệu lần gọi thao tác chỉ mục. | Đếm nhánh mặc định với seed hiện tại. Có 1.865 vòng đi qua nhánh này mà không gọi chỉ mục. Bản thử trong `/tmp` so toàn bộ nội dung sau mỗi vòng đã qua. |
| 3 | CHẶN | [index.rs:555](crates/emberkv-core/src/index.rs:555) | `import_page` có thể đi tới `checked_add(1).expect(...)` khi cần cấp bucket tràn thứ `2^32` và danh sách rỗi đã hết. Đây là nhánh panic trên đường nạp checkpoint. Việc cấp phát hết RAM trước ngưỡng này không được bảo đảm. | Trên bản sao, hạ giới hạn bộ đếm xuống 255 và nạp một chuỗi có `7 × 255 + 1` ô tràn hợp lệ. `import_page` panic với `index overflow area exhausted`. |
| 4 | NÊN SỬA | [index.rs:279](crates/emberkv-core/src/index.rs:279) | Code hiện tại lấp đúng ô rỗng đầu tiên. Bộ test vẫn qua khi đột biến bỏ qua một lỗ trong bucket tràn để chèn vào cuối bucket, làm sai thứ tự duyệt theo `architecture.md` mục 6.1. | Chèn 10 ô cùng tag và nhóm, đánh số `0..9`. Gỡ ô `7`, rồi chèn ô `10`. Commit gốc trả phần đuôi `10, 8, 9`. Đột biến trả `8, 9, 10` và vẫn qua 24 test chỉ mục. |

## Đã kiểm những gì

- Đọc `git log --oneline -5` và `git show` của commit trên. Chạy cổng, thử dữ liệu và cấy đột biến trên các bản sao trong `/tmp`. Worktree vẫn sạch.
- Đối chiếu chữ ký công khai của `Probe`, `Candidates`, `Index` và các hàm trong Hợp đồng. Kiểm bố cục bit của slot 8 byte, phép chọn bucket, vùng chứa 8 ứng viên trước khi dùng `Vec`, và thứ tự duyệt. Nghiệm thu 1, 2, 4 và 5 có test tương ứng. `bump_freq` bão hoà ở 3 và `set_freq` sửa đúng ô.
- Kiểm `used_slots`, `overflow_buckets`, `for_each_slot` và `remove_where`, gồm số bucket chính truyền vào vị từ, số ô bị gỡ và việc nối lại chuỗi khi nhiều bucket tràn liền nhau rỗng. Test riêng lấp đầy hai trang tràn, gỡ bucket ngay trước ranh giới trang, rồi tái dùng bucket đó cho chuỗi khác mà không cấp trang thứ ba. Nghiệm thu 8 qua. Phần toàn byte 0 của nghiệm thu 3 còn vướng phát hiện 1.
- Đo nghiệm thu 7 với 1.000.000 key tự sinh và `ceil(1.000.000 / 7)` bucket chính. `memory_bytes` là 12.862.080 byte, tương đương **12,862080 byte/key**, dưới ngưỡng 13.
- Kiểm nghiệm thu 9 và 10 ở cấp trang, gồm chuỗi ba bucket tràn, trang chính cuối thiếu bucket, thứ tự và số đếm ở word 7, kết quả tra sau khi nạp và ô tràn ghi 0 vẫn được tính vào ranh giới chuỗi. Kiểm thêm 4.096 đầu vào hỏng hoặc ngoài phạm vi. Các ca này đều không panic và số ô đếm được khớp `used_slots`.
- Tám trong chín đột biến độc lập bị test bắt. Chúng đổi bit `freq`, phép chọn trang tràn, bộ lọc nhóm, thứ tự ứng viên khi sang `Vec`, việc trả bucket vào danh sách rỗi, số trả về của `remove_where`, cách tính `memory_bytes` và cách đếm ô tràn bằng 0 khi nạp.
- Đọc D-21 ở commit `97fa663` và soát R4 bằng mắt, gồm kiểu suy luận, phương thức được gọi và macro. Phần chạy của chỉ mục dùng cấu trúc dữ liệu và phép tính thuần. Bộ sinh xác định nằm trong `#[cfg(test)]`. Không phát hiện vi phạm R4.

## Chưa kiểm được

- Nhánh thiếu `scripts/check.sh` và `scripts/sim.sh`, nên chưa chạy được hai cổng này.
- Chưa kiểm INV-7 và INV-8 đến bản ghi thật hoặc qua khôi phục checkpoint đầu-cuối. Bản review này kiểm cấu trúc chỉ mục và dữ liệu trang. Cổng cấu trúc của shard thuộc T-2.6 và đường nạp checkpoint thuộc T-6.3.
- Chưa chạy ở giới hạn thật của bộ đếm bucket tràn. Phát hiện 3 được xác nhận qua đường gọi trên bản sao có giới hạn thu nhỏ.
## Review lại lần 2

- **Commit:** `b06e240f8d1c629c513905e68516b26cfb38e3ad` (`T-2.2: fix review padding-free bucket layout, call-counted model test with per-call checks, no panic at the overflow limit on import, overflow hole test`)
- **Cổng chạy lại:** `cargo fmt --all -- --check` đạt. `cargo clippy --workspace --all-targets -- -D warnings` đạt. `cargo test --workspace` đạt 77 test, gồm 28 test chỉ mục. `scripts/lint-core.sh` in `LINT OK`.
- **Kết luận:** CHẶN

### Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | CHẶN | [index.rs:317](crates/emberkv-core/src/index.rs:317) | `insert` panic khi cần thêm bucket tràn và mọi mã liên kết đã được dùng. Hợp đồng ở `architecture.md` mục 6.1 quy định cấp bucket khi chuỗi hết chỗ, nhưng chưa quy định tiền điều kiện nào bảo đảm nhánh này bất khả đạt. `max_keys` dùng để tính cỡ bảng chính, chưa có ràng buộc cấm chạm ngưỡng. Chữ ký `()` giải thích vì sao hàm không thể báo từ chối, còn đường PUT và chạy lại D0 theo mục 9.2, 9.3 và 13.2 vẫn chịu nhánh panic mà `PROCESS.md` mục 6 cấm. | Chạy `insert_past_the_overflow_bucket_limit_panics`. Với `ovf_limit = 1`, 14 ô hợp lệ được chèn, ô thứ 15 panic với `index overflow area exhausted`. |
| 2 | NÊN SỬA | [index.rs:402](crates/emberkv-core/src/index.rs:402) | `remove_where` xoá ô ngay nhưng chỉ trừ `used` khi quét xong. Nếu bên gọi bắt panic từ vị từ rồi tiếp tục dùng chỉ mục, `used_slots()` có thể lệch với nội dung thực tế. | Chèn hai ô vào cùng bucket. Cho vị từ trả `true` ở ô đầu và panic ở ô sau. Sau `catch_unwind`, `for_each_slot` thấy một ô còn `used_slots()` vẫn trả 2. |
| 3 | NÊN SỬA | [index.rs:722](crates/emberkv-core/src/index.rs:722) | Test kiểm nửa cao của word 7 trên bucket rỗi và bucket chưa dùng. Bucket đang nối trong chuỗi cũng phải giữ nửa cao bằng 0 theo `formats.md` mục 5. | Cấy `reserved = 1` vào bucket đứng trước mỗi liên kết mới do `insert` tạo. Cả 28 test chỉ mục vẫn qua. |
| 4 | NÊN SỬA | [index.rs:1459](crates/emberkv-core/src/index.rs:1459) | Test mô hình sắp xếp ứng viên theo địa chỉ trước khi so, nên có thể bỏ lọt lỗi thứ tự duyệt ở chuỗi dài. | Cấy lỗi duyệt ngược các ô từ bucket tràn thứ tư. Cả 28 test vẫn qua. Ca riêng chèn 35 ô cùng tag và nhóm bắt được đuôi `34..28`, trong khi commit gốc trả `28..34`. |
| 5 | GHI CHÚ | [index.rs:262](crates/emberkv-core/src/index.rs:262) | `Index::new(0)` tự nâng lên một bucket. `formats.md` mục 5 tính số trang từ `nbuckets`, còn Hợp đồng chưa quy định cách xử lý giá trị 0. | `zero_buckets_behaves_as_one` xác nhận chỉ mục cấp 64 byte và xuất được một ô ở trang 0 sau khi chèn. |

### Đã kiểm những gì

- Đọc `git log --oneline 4ba6b91..HEAD` và `git show` của commit duy nhất trong khoảng đó. Đối chiếu toàn bộ T-2.2 với Hợp đồng, Nghiệm thu, INV-7 và INV-8. Soát R4 bằng mắt theo D-21 ở `97fa663`, gồm kiểu suy luận, phương thức và macro. Các thử nghiệm chạy trên bản sao trong `/tmp`. Worktree vẫn sạch.
- **Bố cục bucket:** `-Zprint-type-sizes` xác nhận bản cũ có 4 byte đệm, bản hiện tại có các trường `56 + 4 + 4` byte. LLVM IR bản release ghi đủ 64 byte 0 khi trả bucket. Test xác nhận bucket đã gỡ được cấp lại cho chuỗi khác.
- **Mô hình:** Tái hiện đúng 1.865 vòng rơi vào nhánh mặc định không gọi chỉ mục ở bản cũ. Bản hiện tại thực hiện đủ 1.000.000 lời gọi thuộc cả bảy thao tác, gồm 258 lần `remove_where`. Lập luận trong doc comment đúng cho nội dung ở commit này khi các chuỗi tách biệt và bộ cấp phát chỉ trả bucket mới hoặc bucket rỗi. Đó là tiền đề để suy ra trạng thái ngoài chuỗi được kiểm vẫn giữ nguyên giữa hai lần quét. Tôi cũng chạy bản so toàn bộ nội dung và cấu trúc sau từng lời gọi trên cùng seed. Cả một triệu lời gọi đều khớp.
- **Nạp trang:** Với giới hạn thu nhỏ 255 bucket, dữ liệu gồm `7 × 255 + 1` ô tràn làm bản cũ panic. Bản hiện tại giữ đúng 1.785 ô và qua kiểm cấu trúc. Với checkpoint hợp lệ, `n_overflow_slots` là `u32` theo `formats.md` mục 9.4, và mỗi bucket cấp lúc nạp chứa ít nhất một ô tràn. Giới hạn đó đủ cho một chỉ mục mới nạp checkpoint hợp lệ. Các ca trang cuối thiếu bucket, ô tràn bằng 0 và 4.096 đầu vào sai hoặc ngoài phạm vi đều qua ở cấp chỉ mục.
- **Thứ tự và bộ nhớ:** Ca chèn 10 ô, gỡ ô `7`, chèn ô `10` trả đuôi `10, 8, 9`. Cấy lại lỗi bỏ qua lỗ cho đuôi `8, 9, 10` và test mới bắt được. Phép đo với seed 42, 1.000.000 key và 142.858 bucket chính dùng 12.866.176 byte, tương đương **12,866176 byte/key**, đạt ngưỡng 13.

### Chưa kiểm được

- Nhánh thiếu `scripts/check.sh` và `scripts/sim.sh`, nên chưa chạy được hai script này. Bốn lệnh cổng được yêu cầu đã chạy riêng.
- Chưa chạy ở giới hạn thật gần 256 GiB vùng tràn. Hai đường nạp và chèn tại giới hạn được kiểm bằng bộ đếm thu nhỏ.
- Chưa kiểm INV-7 và INV-8 tới bản ghi thật hoặc khôi phục checkpoint đầu-cuối. Bản review này kiểm cấu trúc chỉ mục và dữ liệu trang.
## Review lại lần 3

- **Commit:** `6b18452bb0aeda2ccdf914a22e9bc6b0965fb5d6` (`T-2.2: fix review insert returns IndexFull instead of panicking, per-slot used count in remove_where, live-chain meta word and traversal-order checks`)
- **Cổng chạy lại:** `cargo fmt --all -- --check` đạt. `cargo clippy --workspace --all-targets -- -D warnings` đạt. `cargo test --workspace` đạt 80 test: 60 test `emberkv-core`, trong đó 31 test chỉ mục, cộng 14 test `emberkv-hash` và 6 test `emberkv-buf`. `scripts/lint-core.sh` in `LINT OK`.
- **Kết luận:** ĐẠT

### Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | GHI CHÚ | [index.rs:309](crates/emberkv-core/src/index.rs:309), [architecture.md:269](docs/architecture.md:269) | Người điều phối đã quyết cho `insert` trả `Result<(), IndexFull>`. Lệch này mới được ghi trong commit message và doc comment. `architecture.md` mục 6.1 vẫn ghi kiểu trả về `()`, và chưa có `D-n` nào ghi lại. Theo R2, tài liệu nên đổi cùng code. Bên tích hợp cần lưu ý thêm một điều. Trên nhánh T-2.4, [ops.rs:313](crates/emberkv-core/src/ops.rs:313) gọi `insert` sau khi đã ghi bản ghi vào segment ở bước 1. `Err` chỉ xảy ra khi bước 2 không gỡ ô nào khỏi chuỗi đó, vì mỗi ô bị gỡ để lại một chỗ trống hoặc một bucket rỗi. Vì vậy, để PUT trả `ERR_FULL` mà không để lại tác dụng, T-2.4 phải hoàn tác lần ghi segment đó. Chỉ mục không có hàm kiểm trước còn chỗ hay không. | Chạy `git -C /home/a/code/wt/T-2.4 grep -n "index.insert" crates/emberkv-core/src/ops.rs`. Lệnh cho thấy dòng 313 và các dòng test 1147, 1154, 1179, 1199 đều bỏ qua giá trị trả về. Sau khi rebase lên T-2.2, `clippy -D warnings` sẽ báo `unused_must_use`. |

### Đã kiểm những gì

- **Commit:** Đọc `git log --oneline 7b86b6a..HEAD`. Khoảng này chỉ có một commit, và tôi đã đọc toàn bộ `git show` của nó. Commit chỉ chạm `crates/emberkv-core/src/index.rs`, nằm trong "Chạm file". Đọc AGENTS.md (R4), PROCESS.md mục 6 và 7, spec T-2.2 kèm các quy ước chung, `architecture.md` mục 6.1, hai báo cáo review trước, và D-21 ở `97fa663`. Mọi thử nghiệm chạy trên worktree tạm trong `/tmp`, đã gỡ xong. Worktree T-2.2 vẫn sạch.
- **Lần 2, #1 (CHẶN, `insert` panic ở giới hạn):** Đã sửa đúng. Vòng duyệt chuỗi trong `insert` chỉ ghi khi tìm thấy ô rỗng. Khi `alloc` trả `None`, nó dừng trước mọi thay đổi: chưa `pop` danh sách rỗi, chưa thêm trang, chưa tăng `ovf_next`. Do đó khi gặp `Err`, chỉ mục còn nguyên. Test `insert_past_the_overflow_bucket_limit_returns_index_full` so từng word của mọi bucket, `used_slots`, `overflow_buckets`, `memory_bytes` và `candidates`. Test này cũng kiểm rằng chuỗi khác vẫn chèn được, lỗ để lại sau `remove` được dùng lại, và bucket rỗi được cấp lại khi đang ở giới hạn. Ba đột biến đều bị bắt: tăng `used` trước `alloc`, gán liên kết giả trước `alloc`, và trả `Ok(())` rồi bỏ ô. Tôi viết thêm một test với `ovf_limit = 64`, gặp `Err` đúng ở ranh giới trang. `memory_bytes` và số trang không đổi. Có một đột biến lọt qua bộ test của commit: thêm trang trước khi kiểm giới hạn. Đột biến này chỉ lộ ra khi giới hạn là bội của 64. Giới hạn thật `u32::MAX` không phải bội của 64, nên ở giới hạn thật đột biến không gây khác biệt. Tôi không tính đó là phát hiện. Kiểu `IndexFull` có `Debug`, `Clone`, `Copy`, `PartialEq` và `Eq`.
- **Lần 2, #2 (NÊN SỬA, `used` khi vị từ panic):** Đã sửa đúng. Tái hiện lại ca hai ô trong một bucket: `used_slots()` bằng 1, khớp nội dung. Tôi viết thêm một test chạy 21 ca, cho vị từ panic ở từng ô của một chuỗi gồm bucket chính và hai bucket tràn, trong khi đã gỡ một phần ô. Sau `catch_unwind`, `used_slots` luôn khớp nội dung và `check_structure` qua. Lý do là bucket tràn chỉ được gỡ khỏi chuỗi sau khi quét xong bucket đó, còn ô đang làm panic thì vẫn ở lại. Chỉ mục vẫn chèn tiếp được. Đột biến trừ `used` một lần ở cuối bị cả hai test bắt.
- **Lần 2, #3 (NÊN SỬA, nửa cao word 7 của bucket trong chuỗi):** Đã sửa. Cấy lại `reserved = 1` vào bucket đứng trước liên kết mới, như cách tái hiện của lần 2. Lần này 11 test hỏng, gồm `check_structure` và `live_chain_meta_words_hold_only_the_link`. Test sau còn kiểm word 7 của chuỗi do `import_page` dựng.
- **Lần 2, #4 (NÊN SỬA, thứ tự duyệt ở chuỗi dài):** Đã sửa. Cấy lại lỗi duyệt ngược từ bucket tràn thứ tư. Cả `long_chain_candidates_keep_traversal_order` và test mô hình đều bắt được. Test mô hình giờ so `candidates` theo đúng thứ tự với một mô hình vị trí riêng, trước khi sắp xếp. Mô hình này áp quy tắc ở mục 6.1 độc lập với code: lấp ô rỗng đầu tiên, thêm nhóm ở cuối, bỏ nhóm tràn rỗng. Sau mỗi lời gọi, nó so vị trí từng ô của chuỗi bị chạm.
- **Lần 2, #5 (GHI CHÚ, `new(0)`):** Doc comment đã ghi rõ cách xử lý.
- **Các phát hiện lần 1:** Không thấy thoái lui. `Bucket` vẫn là `repr(C)`, có assert cỡ 64 byte và không có vùng đệm. Test mô hình vẫn đếm đủ 1.000.000 lời gọi. Test `import_stops_at_the_overflow_bucket_limit` vẫn qua. Cấy lại lỗi bỏ qua lỗ trong bucket tràn thì bị `hole_in_an_overflow_bucket_is_refilled_in_place` và test mô hình bắt.
- **Độ nhạy của test:** Thử thêm hai đột biến. Chèn vào ô rỗng cuối cùng thay vì ô đầu làm hỏng 12 test. Không gỡ bucket tràn rỗng nằm cuối chuỗi trong `remove_where` làm hỏng 3 test. Tổng cộng 10 đột biến đã thử, 9 bị bắt. Đột biến còn lại tương đương ở giới hạn thật, như đã nói ở trên.
- **Hợp đồng và Nghiệm thu:** Chữ ký các hàm khác vẫn khớp Hợp đồng. Nghiệm thu 1 đến 10 vẫn có test và đều qua, kể cả phép đo byte/key của nghiệm thu 7. Soát R4 bằng mắt theo D-21: phần thêm mới chỉ dùng `Result` và cấu trúc dữ liệu thuần. `catch_unwind` chỉ nằm trong `#[cfg(test)]`. Không có I/O, đồng hồ hay số ngẫu nhiên. Không có `unwrap`, `expect` hay `panic!` mới ngoài test.

### Chưa kiểm được

- Nhánh không có `scripts/check.sh` và `scripts/sim.sh`, nên chưa chạy được hai script này. Bốn lệnh cổng được yêu cầu đã chạy riêng.
- Chưa chạy tới giới hạn thật `u32::MAX` bucket tràn, khoảng 256 GiB. Đường `Err` và nạp ở giới hạn được kiểm bằng giới hạn thu nhỏ 1 và 64.
- Chưa kiểm phần T-2.4 xử lý `IndexFull`, tức ánh xạ sang `ERR_FULL` và hoàn tác lần ghi segment. Phần đó nằm ở nhánh khác và làm khi rebase.
- Chưa kiểm INV-7 và INV-8 tới bản ghi thật hoặc qua khôi phục checkpoint đầu-cuối.
