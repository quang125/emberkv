# Bugs worth reading about

## BUG-1: a value that pretends to be a record

**Found by** an agent that was checking the argument for another rule, before any test had failed.

When a store opens after a crash, it may have to read at the start of a disk block without knowing whether a record begins there. A client could send a value containing the bytes of a valid record. If a crash tore the outer record in the right place, the inner bytes were replayed as a command nobody had sent, overwriting acknowledged data. A variant needed no crash at all and made the store impossible to open.

The checksum proved that the bytes were *intact*, not that the store had *written them as a record*.

**Fix (D-24):** the checksum also covers the low eight bytes of a random store ID that is never sent to clients.

## BUG-2: deleting a file somebody else is using

**Found by** a reviewer from another vendor, in a task the plan had marked "review not needed".

`format --force` waits for the lock of the old store file and then deletes the file by name. If the file was replaced while it waited, it held the lock of the old file and deleted the new one, even though a running server had it open.

**Fix:** after taking the lock, compare the device and inode of the open file with the device and inode the path names now. The store is also built under a temporary name and gets its real name only when it is complete.

**Consequence for the process:** every task that touches data files is now reviewed, whatever the plan says.

## A hole in the simulator

A reviewer planted a crude bug: the store refuses *every* durable write. The simulation gate passed it, however many seeds it ran; only one small test noticed. Nothing had been acknowledged, so nothing could be lost, and every rule held.

**Fix:** the simulator counts acknowledged durable PUTs, in total and after a reopen, and a run of 100 or more seeds without any fails.

Safety checks alone are not enough. Something must also check that the system does its job.
