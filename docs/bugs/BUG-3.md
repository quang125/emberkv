# BUG-3: The fd shortage test fails now and then

- **Status:** FIXED
- **Level:** NOTE (a test; the driver is right)
- **Found by:** the author of D-27, whose full test run failed once
- **Where:** `accept_shortage_child` in `crates/emberkv-uring/tests/net.rs`.
- **Seen:** `accept_pauses_on_fd_shortage_and_recovers` failed 1 of 84 runs, then 4 of 30 on a loaded machine, always with exactly one connection accepted: `left: 1, right: 0`.
- **Cause:** For an accept, the kernel first reserves an fd number and gives it back when no connection is waiting. The test filled every free number while the driver thread was starting its first accept. If the filling ended inside that moment, it counted the reserved number as used. The number became free again, and the first client got it.
- **Fix:** The test fills the numbers only after the driver has ticked once. The driver ticks after its first submission has returned, so the reserved number is free again by then. Later accepts find no number to reserve.
- **Check:** on the same loaded machine the old test failed 4 of 30 runs, the fixed one 0 of 400.
