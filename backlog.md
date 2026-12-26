# Backlog

All open work, in one place. `requirements.md` says what we need and why, `design.md` says how it works, and this file says what is still to do.

## How it works

- **Inbox:** anyone adds anything here, in any form. One vague line is enough.
- **Now:** what is being worked on, at most two items.
- **Next:** in order, the most important first. Each item says why it matters and when it is done.
- **Later:** grouped by milestone, roughly in order. One or two lines each.
- **Ideas:** may never happen. They need a decision or a reason first.

Rules:

1. **Items get more concrete as they move up.** Details for far-off items would be outdated before they are used.
2. **Things found along the way are added at once**, not fixed in passing, unless they block the current item. Possible data loss goes to the top of Next.
3. **Finished items are deleted** in the commit that finishes them, and that commit names the number. Git keeps the history. Lasting knowledge goes into `design.md`.
4. **Review after each milestone, or when Next has fewer than three items:** empty the inbox, check whether each item is still true, merge duplicates, delete what no longer matters, sort again.
5. **Numbers stay the same** when items move, and are never reused. Next free number: 71.

Order of importance: possible data loss, security, what the current milestone needs, everything else.

## Inbox

Empty.

## Now

Nothing in progress.

## Next

### 18. Faster copying of many small files

- **Why:** on Daniel's desktop, 10,000 tiny files take between 21 and 86 s, a plain disk needs 0.7 s in the test environment. Copying 2,000 files of one byte writes 180 to 420 MB to the disk.
- **Known so far:** programs wait while the client syncs its database, because both need the same lock. It syncs about 1,500 times for 2,000 files, which took 31 to 48% of the time in fast runs. Slow runs with the same program happen when it is 3 to 5 times slower; the likely reason is that syncing takes longer then, but that isn't measured yet.
- **Done when:** no program waits for a sync it hasn't asked for, a copy causes a few syncs per second instead of hundreds, and 10,000 tiny files reliably take less than 10 s on the desktop. All power cut tests still pass.

### 70. Keep planted bugs and measurements

- **Why:** planted bugs show that the tests still notice what they were written for. So far they were applied by hand and thrown away, as were the scripts that compared HTTP versions and timed listing and small files on the desktop.
- **Done when:** each important planted bug is a small patch in the repository that names the test which must fail. `just planted` applies them one by one to a copy, and reports bugs nobody notices and patches that no longer fit. The desktop timings and the comparison of HTTP versions can be repeated with one command each.

### 9. Notice a new network at once

- **Why:** a router that sends requests straight back makes one address enough at home and elsewhere. But when the laptop changes networks, a movie stops for about 7 seconds, and changes from others need up to 16 seconds. Without any connection for longer than about 10 seconds, reading fails with an error.
- **Done when:** the client hears from Linux that the network has changed and connects again within a second. Reading waits a sensible time for a connection before it fails. Both are tested through Caddy.

### 15. Continue after the server is restored from a backup

- **Why:** clients that know more than the backup stop. That is safe, but they can't send the missing changes again yet, although they may have the only copy.
- **Done when:** after a restore, clients offer everything the backup lacks and they still have. Nothing newer on the server is overwritten, the status names what couldn't be recovered, and the simulator covers restores at any moment.

## Later

### Milestone 2: pending changes

- **13. Upload only changed parts** of large files.
- **14. Priorities:** opened files before bulk transfers. Also for parts read ahead: at 1 MB/s, opening another file right after playing a movie took 2 s.
- **16. Upload files that stay open for a long time.** Currently they wait until they are closed.
- **17. Copy in millions of files at once.** Pending changes are kept in memory, so this may need too much. All changes also go into one message, which the server refuses above 32 MB: with several hundred thousand at once, nothing would be uploaded any more. Nothing is lost, but it doesn't recover by itself.
- **19. Instant moving and copying inside the folder.** Moving already is, except between shared folders later. Copies could reuse the content instead of reading and storing it again.
- **20. Bad connections with real processes:** delay, lost packets, 1 MB/s. So far mostly simulated.
- **60. Full speed on a gigabit connection:** at least 80 MB/s for large files in both directions, as in the requirements. So far only measured on one machine, without a real network. Many small files are number 18.
- **21. Config file and proper command line**, e.g. with `clap`.
- **22. Symbolic links, hard links, extended attributes, permissions.** Decide what to support; at least symbolic links are common. Until then, `chmod 600` seems to succeed but has no effect.
- **67. Date of the top folder.** It is always 1970.

### Milestone 3: users, sharing, old versions

- **23. Users and permissions.** Currently every device sees and may change everything. Knowing a checksum must neither reveal that some content exists nor give access to it, also not through `Offer`, `Create` and `SetContent`.
- **24. Share folders** with chosen users, without an admin.
- **66. Trash.** Deleting in GNOME Files moves files into a folder `.Trash-1000` at the top, which is uploaded like any other. Others must not see it, and moving something there out of a shared folder must delete it for everyone.
- **25. List and restore old versions and deleted files.**
- **26. Clean up unused content on the server.** Dangerous, see `design.md`, section 6. Until then, nothing is deleted.
- **27. Storage limits per user.** Also for unfinished uploads: a client can fill the server's disk today.
- **28. Readable folder tree** for recovery without our software.
- **29. Alerts on mass changes.**

### Milestone 4: web access

- **30. Web interface** that works on phones.
- **31. Public links** with password and expiry date.
- **32. Thumbnails** made by the server.

### Milestone 5: trial

- **46. Versions of the programs themselves.** Protocol and databases have their own numbers. Still open: numbers for client and server, the layout of the content folders, and what may be combined with what.
- **44. Old database copies** are kept after every upgrade and never removed. Remove them once the new version has worked for a while.
- **53. Limits for slow and very many connections**, so one client can't use up all of the server's. Also check the token before reading up to 32 MB of a request.
- **33. Installation, updates and monitoring** of client and server as services.
- **34. Separate backup**, including a tested restore.

### Any time

- **57. Large uploads block everyone at the end.** The server checks the checksum of the complete file while nobody else is served. For 10 GB from a slow disk, that could be a minute.
- **58. A full disk on the server** makes it forget which parts of all unfinished uploads it has, so they start again. Nothing is lost.
- **59. Old answers are never removed.** The server keeps its answer to every change, to recognize repeated ones. Clients could say which they no longer need.
- **61. Btrfs makes mistakes after a power cut**, both rarely. In about 1 of 300 test runs with many cuts each, it could not be mounted (`failed to recover log trees`, `Object already exists`). In others, it gave the name of one file to another. The client notices wrong names in its cache and fetches those files again. Find out whether these are known bugs, report them with a small example otherwise, and decide which file system to recommend for laptops.
- **62. Two power cuts in a row**, the second one while client or server still recover from the first. `just power` always lets them finish.
- **63. Several programs that write the same open file one after the other**, as in `(first; second) > file`. When the first one ends, the half-written state becomes a version on this device. It isn't uploaded before the file is closed, but a crash at that moment would leave it in place of the old one.
- **35. Mutation testing for `storage`, `server` and `core/src/client.rs`.** Done for the rest of `core`. In `core/src/server.rs` it found 42 changes that no test noticed.
- **54. Fuzzing guided by coverage** (`cargo-fuzz`) for everything that reads foreign bytes. Our random tests don't know which inputs reach new code.
- **55. Run the checks automatically** once the project is hosted somewhere, and the long simulation every night.
- **56. Check stored content regularly** against its checksums, so silent damage is noticed while there still is a backup. Belongs to 42.
- **36. Profiling and multithreading.** Measure first where time is spent, e.g. for 18.
- **69. Limit connections per device.** Each client keeps one open to wait for news. A compromised device could open thousands, and nothing stops it yet. Limits per address would need the header `X-Forwarded-For`, believed only from the reverse proxy.
- **42. Damaged content on the server** is noticed when it is read, but only written to the log. It should be reported, and restored from the backup or a client that has it.
- **43. Reading on a full disk.** If pending changes fill the disk, uploaded files larger than about 4 MB can't be opened until there is space. They could be read without storing them.
- **37. Review how we use SQLite** against current recommendations: settings, indexes, queries.
- **49. Use waiting times during the first list.** At 1 MB/s it takes 165 s, of which only 128 s are the transfer. The client could ask for the next block while it stores the last one.
- **38. A folder with 250,000 entries takes 0.65 s to list.** Probably rare.

### Polishing

- **8. "Always keep here"** for folders: downloaded ahead, also what is added later, and never removed from the cache. The status tells whether they are complete or don't fit on the disk.
- **11. Opening a photo folder must not download it.** GNOME Files reads every picture completely to make thumbnails: 100 MB for 60 photos; for movies a part, 14 MB for one of a minute. It downloads nothing if thumbnails are already in `~/.cache/thumbnails`. Our own thumbnail program can be registered in `~/.local/share/thumbnailers` and is then used instead of the normal one. The thumbnails should come from the server (32), made by a separate program without network and without access to other files.

## Ideas

- **39. `turmoil`** to simulate the network with the real client and server code. It works with `tokio` only, but our client uses blocking connections and threads. Decide with number 20, or if the client moves to `tokio`.
- **65. Shorten failing runs automatically**, as `proptest` does: leave out steps as long as the failure stays. Our simulator only prints the whole run. Its steps depend on each other through one random number, so they would first have to become a list.
- **40. OAuth** or another external login. Is it worth it for five users?
- **45. Server also accepts the previous protocol**, so clients can be updated a bit later. Until they are, they can't open files that aren't cached. Worth it before the trial or with a phone app, not while the protocol still changes often.
- **47. WebDAV or SFTP** as an additional access for phones and other programs. Not a replacement for our protocol: neither has pending changes, change lists or conflict checks. WebDAV could spare us a phone app.
- **48. Other storage than a local disk**, e.g. S3. The core already reaches storage only through an interface; the server's content files don't yet. Needs a reason first.
- **41. Per-folder cache rules**, e.g. "remove movies after one day".

## Questions for Daniel

Open decisions are in `design.md`, section 11, and `requirements.md`, section 8. The next one needed is how long to keep old versions, before 25 and 26.
