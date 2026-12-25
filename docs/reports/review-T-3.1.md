# Review T-3.1 và T-3.2

- **Commit:** `e4f0cda` (T-3.1), `40b71ba` (T-3.2). Phạm vi `git diff cf5ef46..40b71ba`.
- **Cổng chạy lại:** `scripts/check.sh` đã qua theo yêu cầu, không chạy lại. `scripts/sim.sh quick` không chạy (chưa có `Shard` nào dùng code này).
- **Kết luận:** T-3.1 ĐẠT. T-3.2 ĐẠT. Không có `CHẶN`.

## Phát hiện

| # | Mức (CHẶN, NÊN SỬA, GHI CHÚ) | File:dòng | Vấn đề | Cách tái hiện |
|---|---|---|---|---|
| 1 | NÊN SỬA (T-3.1) | [stage-3.md:68](docs/stages/stage-3.md:68), [architecture.md:430](docs/architecture.md:430), [segtab.rs:346](crates/emberkv-core/src/segtab.rs:346) | Spec T-3.1 viết "Ảnh tính vào `ram_segs`; không còn segment RAM cho ảnh thì trả `None`" cho mọi dòng của `alloc_ssd` và `open_reserved`. Mục 8.1 loại bộ đệm dựng segment CKPT khỏi `ram_segs`. Code theo 8.1. Lựa chọn này đúng: 8.1 nói riêng về CKPT, INV-15 dẫn tới 8.1, và một checkpoint không được kẹt vì hết RAM. Nhưng hai tài liệu mâu thuẫn, và luật R8 đòi ghi vào "Câu hỏi mở" thay vì tự chọn; commit không sửa spec và không ghi gì. Nên thêm "trừ dòng CKPT (mục 8.1)" vào spec T-3.1. Không cần đổi code. | Đọc ba chỗ. Test `images_of_ssd_segments_share_the_ram_budget` khoá hành vi hiện tại. |
| 2 | GHI CHÚ (T-3.2) | [commit.rs:154](crates/emberkv-core/src/commit.rs:154) | `open_next` gọi `set_epoch` trước `open_reserved`. Khi `open_reserved` trả `false` vì hết RAM, `append` trả `None` nhưng epoch của `SegTab` đã đổi, trái chữ "mọi trạng thái giữ nguyên". Chỉ thấy được khi epoch của `SegTab` khác epoch của `D0Log`; T-3.4 bước 10 đặt hai giá trị bằng nhau nên đường thật không gặp. Hàm `state()` trong test không so epoch. Cách gọn: đòi nơi gọi đặt epoch trước, hoặc khôi phục epoch cũ khi thất bại. | `SegTab::new(1, 20, 1)` chưa `set_epoch`, `D0Log::new(seg0, 7)`, `alloc_ram`, `append` trả `None`, `free_ram`, `alloc_ram`: phần đầu segment RAM mới mang epoch 7 thay vì 0. Đã chạy. |
| 3 | GHI CHÚ (T-3.1) | [segtab.rs:272](crates/emberkv-core/src/segtab.rs:272) | `cancel_reserved` là `pub` và đưa `Reserved` về `Free` mà không phát `Trim`; sơ đồ ở mục 7.3 không có bước này, và mục 7.3 đòi `Trim` mỗi lần một segment SSD về `Free`. Chỗ dùng hiện tại an toàn: segment vừa được lấy trong cùng lời gọi, chưa ghi gì, nên chưa có gì để trim. Gọi nhầm nó trên segment đặt trước thật của D0 thì `next_seg` đã ghi trong phần đầu sẽ trỏ vào một segment rỗi. Nên để `pub(crate)`, hoặc ghi rõ trong chú thích là chỉ dùng để hoàn tác ngay. | Đọc code. Không có lỗi để tái hiện. |
| 4 | GHI CHÚ (cả hai) | [STATE.md](docs/STATE.md) | Chưa có dòng nào cho T-3.1 và T-3.2 trong `STATE.md` trên nhánh này. Người điều phối có thể giữ file này ở nhánh khác. | `grep -n "T-3\." docs/STATE.md` không ra dòng nào. |

## Các quyết định của tác giả

- **Ảnh CKPT không tính vào `ram_segs`:** chấp nhận về nội dung, xem phát hiện 1.
- **`clean` chỉ đúng với byte 1:** chấp nhận. Bảng ở `formats.md` mục 8.1 chỉ định nghĩa giá trị 1, danh sách lỗi của `decode_superblock` không có lỗi nào cho byte này, và giá trị lạ dẫn về đường khôi phục sau crash, là đường an toàn.
- **Hàm công khai thêm:** `ssd_offset`, `ssd_ids_in_use`, `reserve_*` trên `SegTab` và `next_lsn`, `open_seg`, `reserved_seg` trên `D0Log` chỉ đọc, và T-3.3 cần chúng cho ngưỡng nhận lệnh và `check_invariants`. Chấp nhận. `cancel_reserved` là hàm duy nhất đổi trạng thái, xem phát hiện 3.

## Đã kiểm những gì

- **Thử phá bằng ngẫu nhiên trên `SimDisk`** (test tạm trong `/tmp/rv31`, đã xoá cùng worktree). Mỗi seed là một kho, mở lại 3 đến 8 lần. Mỗi lần chạy: nối bản ghi cỡ 0 đến 8192 byte (có loại kết thúc đúng ở biên khối), bản ghi xoá, `pump` lúc ngẫu nhiên, `WriteDone` theo thứ tự ngẫu nhiên, `SyncDone` trễ, xen segment RAM và segment dòng C, rồi crash ở bất kỳ điểm nào với năm kiểu số phận (mất hết, áp hết, rách, lỗ, trộn). Luật chạy lại ở `formats.md` mục 7.6 và cách dựng đuôi ở T-3.4 bước 6, 7 được viết lại riêng từ tài liệu. Có lúc `Trim` không tác dụng, để byte cũ còn trên đĩa.
  - Kết quả: 1.000 seed bản release, 5.479 lần crash, 71.598 lô, 1.619 lô vắt qua từ hai segment, 3.538 lần mở segment D0; 60 seed bản debug có kiểm tràn số. Không vi phạm.
  - Sau mỗi crash: mọi bản ghi đã báo bền còn đủ và đúng từng trường; không bản ghi cũ hay rách nào được nhận; `first_lsn` của mỗi segment đúng bằng LSN của bản ghi ở offset 64. Crash lúc còn lô chưa bền giữ thêm một phần đầu hợp lệ của lô ở 1.413 lần.
  - Trong lúc chạy: `submit_write` không lần nào bị từ chối (INV-10); `durable_lsn` chỉ đổi ở `SyncDone` và bằng đúng LSN cuối của lô; `Sync` chỉ ra sau `WriteDone` cuối; `IoId` không lặp lại trong một lần chạy và `take` lần hai trả `None`; `free_at_alloc > reserve_at_alloc`; `ram_used` bằng số ảnh đếm từng cái.
- **`append` bị từ chối:** khoảng 73.000 lần vì hết segment SSD và 136.000 lần vì hết RAM. Mỗi lần, bảng segment kể cả byte của ảnh, số segment rỗi, `ram_used` và toàn bộ `D0Log` bằng trước khi gọi. Epoch của `SegTab` không nằm trong ảnh chụp đó, xem phát hiện 2.
- **`resume`:** cả ba dạng (giữa segment, chỉ có phần đầu, segment `Reserved` với `reserved = None`) đều chạy trong bộ ngẫu nhiên: 577 lần đuôi ở cuối segment, 25 lần chỉ có phần đầu mà không bản ghi nào được nhận.
- **Byte trên đĩa:** so từng offset của superblock với bảng mục 8.1, gồm `EMBRKVSB` (D-6), hai vùng dự trữ 65 đến 71 và 96 đến 4091, `crc` trên byte 0 đến 4091. Mẫu byte cố định trong test được dựng tay từ bảng. Thứ tự kiểm của `decode_superblock` đúng Hợp đồng. `format` phát đúng ba hành động và không chạm vùng segment. Phần đầu segment dùng `encode_seg_header` đã có từ chặng 2.
- **Mức dự trữ:** 2, 6, 8, 10 với `N = 0`; so sánh "lớn hơn" cho cả bốn loại dòng.
- **8 mutant**, mỗi cái bị bộ test sẵn có bắt, ghi một test rơi: không dời `fill` sau khi nộp (`many_batches_never_write_a_block_twice_and_survive_a_crash`); phát `Sync` sau `WriteDone` đầu tiên (`a_batch_across_two_segments_is_two_writes_and_one_sync`); `durable_lsn` lấy theo `next_lsn` lúc `SyncDone` (`records_appended_during_a_commit_go_to_the_next_batch`); bỏ `cancel_reserved` (`append_without_a_ram_segment_changes_nothing`); bỏ `set_epoch` (`walking_a_segment_gives_every_record_in_lsn_order`); mức dự trữ lệch một (`ssd_allocation_takes_the_smallest_id_above_the_reserve_only`); không tăng thế hệ của `IoId` (`ids_in_flight_are_distinct_and_old_ids_stay_dead`); tính cả ảnh CKPT (`images_of_ssd_segments_share_the_ram_budget`).
- **R4 và D-21 bằng mắt:** bốn file chỉ dùng `std::collections`, `std::rc`, `std::mem` và kiểu của crate. Không I/O, đồng hồ, số ngẫu nhiên hay luồng.
- **Panic:** hai `unreachable!` (`commit.rs:182`, và bộ đệm cỡ `SB_SIZE` trong `format`) không tới được: segment có bản ghi chưa nộp luôn còn ảnh, và cỡ bộ đệm là hằng số đã kiểm lúc biên dịch. Các `assert!` còn lại là lỗi lập trình viên. `decode_superblock` không panic với dữ liệu bất kỳ. T-3.4 phải tự chặn `d0_first_seg` vượt `ssd_segs`; `nbuckets = 0` đã được `Index::new` xử lý.

## Chưa kiểm được

- `WriteDone` và `SyncDone` mang lỗi: Hợp đồng giao cho `Shard::handle` ở T-3.3. `D0Log` không có đường nào báo bền khi nơi gọi không chuyển sự kiện lỗi tới.
- Đường qua `Shard` và `Harness`, `check_invariants` cho INV-11, 16, 17, 18 (T-3.3), khôi phục thật (T-3.4). Phần khôi phục trong bộ ngẫu nhiên là bản viết riêng của người review, không phải code của dự án.
- Superblock mới nhất hỏng rồi mở bằng bản cũ (epoch lấy từ bản ghi) không nằm trong bộ ngẫu nhiên.
