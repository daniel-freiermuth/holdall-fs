# File server requirements

Status: draft for review. Describes what is needed, not which product or design provides it.

## 1. Summary

A central file server for five people. Its files appear on Linux as a normal folder: everything is visible, content downloads when opened, and changes upload in the background. Users share folders with each other and create public links without an admin.

If requirements conflict, this order decides:

1. **Never lose data silently.**
2. **Limit the damage a compromised user can do.**
3. **Feel like a local disk.**
4. **Make sharing easy.**
5. Everything else.

## 2. How to read this

**Priority**

| | Meaning |
|---|---|
| **Must** | A solution without it is rejected |
| **Should** | Important. Leaving it out needs a deliberate decision |
| **Could** | Welcome, but must not delay or complicate the rest |

**Source**

| | Meaning |
|---|---|
| **Stated** | You asked for it |
| **Confirmed** | Suggested to you, and you agreed |
| **Derived** | Follows from something you said |
| **Proposed** | A suggestion you haven't confirmed |

Unless confirmed, priorities are an interpretation of our discussion, even for stated requirements. All numeric targets are proposed.

## 3. Context

| Fact | Consequence |
|---|---|
| Five users, usually cooperating, not fully trusted because accounts or devices may be compromised | Permissions must be enforced by the server, and damage must be reversible |
| Mostly Linux, maybe phones | The Linux folder comes first; phones need basic access |
| Almost always connected, usually over the internet | Full offline work is not a main goal; latency matters |
| Latency of 3–50 ms | One round trip per small operation adds up quickly |
| Server upload of 1 MB/s | This limits all remote downloads, shared by everyone |
| Server download of about 20 MB/s (your estimate) | Remote uploads are usually limited by the user's own connection instead |
| Uploads may stay pending for a long time | Pending changes must be visible, protected and fully usable |
| Much faster access when local to the server | Large transfers should benefit from it automatically |
| About 3 TB, mostly movies, music and photos that are rarely opened | Clients cannot hold everything and don't need to |
| Each user mostly works with a few files | A local cache should be very effective |
| Files range from 10 GB each to thousands of small ones | Both extremes must work well |
| Possibly millions of files in total | The file list itself becomes large and must load step by step |

At 1 MB/s, downloading a 10 GB file takes about 2 h 47 min and all 3 TB about 35 days. **No software can make the first remote download faster than the connection.** Uploading the same 10 GB file takes at least 8 min at 20 MB/s, and longer if the user's own connection is slower.

Earlier experience also shapes this document: Nextcloud was far too slow, and Seafile lost trust because it appeared to lose files silently.

## 4. Requirements

### 4.1 Data safety

This is the most important section. A slow system is annoying; one that loses files unnoticed is useless.

| ID | Requirement | Priority | Source | Why |
|---|---|---|---|---|
| SAFE-1 | No data is lost or corrupted silently. Any failure is reported clearly to the user | Must | Stated | The main reason for leaving Seafile |
| SAFE-2 | The server confirms a file only after checking its full content and storing it durably | Must | Derived | Interrupted uploads must never look successful |
| SAFE-3 | The client keeps pending changes until the server confirms them, however long that takes, including across crashes, restarts and lost connections | Must | Stated | Pending changes exist nowhere else |
| SAFE-4 | An interrupted upload never replaces or damages the previous version | Must | Derived | Dropped connections are normal on the internet |
| SAFE-5 | A missing file is never treated as a deletion. Only an explicit delete removes it | Must | Derived | Prevents a glitch from turning into mass deletion |
| SAFE-6 | If two people change the same file, both versions are kept and the conflict is shown | Must | Derived | "Last one wins" is silent data loss |
| SAFE-7 | Deleted, overwritten or encrypted files can be restored from history that users cannot erase | Must | Derived | Covers mistakes, bugs and ransomware |
| SAFE-8 | There is a separate backup that a compromised server cannot delete | Must | Confirmed | History on the same server doesn't survive losing that server |
| SAFE-9 | Stored files are checked regularly for corruption | Should | Proposed | Finds damage while a good copy still exists |
| SAFE-10 | Restoring from backup is tested regularly | Should | Proposed | An untested backup may not work |
| SAFE-11 | Files remain readable on the server under their real names without this software; a read-only folder tree is enough | Should | Confirmed | Avoids lock-in and simplifies recovery |
| SAFE-12 | If the server refuses a pending change, e.g. because access was revoked or storage is full, the client keeps it, reports it and lets the user save it elsewhere | Must | Derived | Pending data must never be lost, and long waits make this more likely |

**Known limit:** a pending change exists only on the client device. If that device or its disk is lost or destroyed before the upload finishes, the change is lost too. No software can prevent this, and long pending times increase the risk. The status display (FS-7) must therefore make clear whether everything is safely stored.

### 4.2 Linux folder

| ID | Requirement | Priority | Source | Why |
|---|---|---|---|---|
| FS-1 | The server appears as a normal folder that works with file browsers, the terminal and ordinary programs | Must | Stated | It should behave like a local disk |
| FS-2 | All files the user may access are listed, whether downloaded or not | Must | Stated | Users need to see everything without storing 3 TB |
| FS-3 | Opening a file downloads it automatically | Must | Stated | No manual syncing |
| FS-4 | Saving finishes locally. The upload then runs automatically in the background and may take hours | Must | Stated | No manual syncing, and no waiting for the network |
| FS-5 | Browsing is nearly instant, including folders not visited before | Should | Derived | Waiting on each folder would not feel local |
| FS-6 | Parts of large files can be read without downloading the whole file | Must | Derived | Needed to play or skip through movies |
| FS-7 | The user can clearly see what is pending, failed or safely stored, including upload progress and how long changes have been waiting | Must | Stated | Long pending times were accepted on this condition |
| FS-8 | Changes by others appear without remounting | Should | Derived | Shared folders must stay current |
| FS-9 | Renames, permissions, timestamps and file locks work as programs expect | Should | Proposed | Many programs rely on them when saving |
| FS-10 | Thumbnails and search tools don't cause mass downloads | Should | Derived | One photo folder could block the 1 MB/s connection for hours |
| FS-11 | Pending files can be opened, edited, renamed and deleted like any other file, even during their upload or without a connection. The server never stores a mix of two versions | Must | Stated | Long pending times were accepted on this condition |

### 4.3 Local cache

| ID | Requirement | Priority | Source | Why |
|---|---|---|---|---|
| CACHE-1 | Opened and saved files are kept locally and reused | Must | Stated | Most people use the same few files, and downloading again is slow |
| CACHE-2 | The cache policy is configurable | Should | Stated | You described this as ideal, and devices differ |
| CACHE-3 | The policy covers maximum size and minimum free disk space | Should | Proposed | The cache must not fill the disk |
| CACHE-4 | The policy can differ by folder, e.g. always keep documents but remove movies after a day | Could | Confirmed | Documents and movies are used very differently |
| CACHE-5 | Files or folders can be marked "always keep here" | Should | Proposed | Avoids slow downloads for important files |
| CACHE-6 | Pending changes are never removed to free space | Must | Derived | They may be the only copy (SAFE-3) |
| CACHE-7 | A cached file is never shown as current when it is known to be outdated | Must | Derived | Editing an old version creates conflicts |
| CACHE-8 | Cached files that are not pending can be read while offline | Could | Confirmed | Useful, but you are almost always connected. Pending files are covered by FS-11 |
| CACHE-9 | Cached files that are not pending can be edited offline and uploaded later | Could | Confirmed | Adds more conflict cases for a rare situation. Pending files are covered by FS-11 |

### 4.4 Speed and network

| ID | Requirement | Priority | Source | Why |
|---|---|---|---|---|
| NET-1 | Everyday work feels fast over the internet at 3–50 ms latency | Must | Stated | Nextcloud was rejected for being slow |
| NET-2 | Uploading thousands of small files avoids a server round trip per file | Could | Confirmed | Slow uploads of many small files are acceptable. Saving them must still not wait for the network (FS-4) |
| NET-3 | Local access to the server uses the full local speed | Must | Stated | Makes large transfers practical |
| NET-4 | Switching between local and remote is automatic, with the same folder path | Should | Derived | Users shouldn't manage two setups |
| NET-5 | Open files and transfers survive a network switch | Should | Proposed | Laptops move between networks |
| NET-6 | Interrupted transfers resume instead of starting again | Must | Derived | Restarting a 10 GB transfer could waste hours |
| NET-7 | Opening a file takes priority over bulk transfers and public links | Should | Derived | One download could otherwise slow everyone down |
| NET-8 | Local access uses the same permissions and safety checks as remote access | Must | Derived | A compromised device may also be on the local network |

### 4.5 Users and sharing

| ID | Requirement | Priority | Source | Why |
|---|---|---|---|---|
| SHARE-1 | Each user has their own account and private space | Must | Derived | You asked for users, and they don't fully trust each other |
| SHARE-2 | Users can share folders with chosen users without an admin | Must | Stated | Depending on an admin was explicitly unwelcome |
| SHARE-3 | Users can share single files with chosen users | Should | Stated | Sharing a whole folder may reveal too much |
| SHARE-4 | A share can be read-only or allow editing | Must | Derived | Not everyone who may read should be able to change |
| SHARE-5 | Shared folders appear in the recipient's Linux folder | Should | Derived | Sharing should work where people already work |
| SHARE-6 | Users can see and revoke everything they share | Must | Derived | Forgotten access is a security risk |
| SHARE-7 | Users can create public links for people without an account | Must | Stated | Needed to share with outsiders |
| SHARE-8 | Public links can have a password and expiry date, and expire by default | Should | Proposed | Limits the damage from leaked links |
| SHARE-9 | Public links can allow uploads | Could | Proposed | Useful for receiving files, but opens a way to abuse storage |

### 4.6 Security

The main threat is **a legitimate user's account or device being taken over**. An attacker can then read whatever that user can read. The goal is to limit everything beyond that.

| ID | Requirement | Priority | Source | Why |
|---|---|---|---|---|
| SEC-1 | The server checks every permission and never relies on the client | Must | Derived | A compromised client can lie |
| SEC-2 | All traffic is encrypted and the client verifies the server | Must | Derived | Access is over the internet |
| SEC-3 | Each device has its own access that can be revoked separately | Should | Proposed | A lost laptop shouldn't lock out every device |
| SEC-4 | Disabling a user also stops their devices and public links | Must | Derived | Otherwise an attacker could keep access through a link |
| SEC-5 | Users cannot change or delete the recovery history | Must | Derived | Otherwise ransomware could destroy it (SAFE-7) |
| SEC-6 | Storage limits apply per user and include old versions | Should | Confirmed | One account could otherwise fill the server |
| SEC-7 | Unusual mass changes or deletions trigger an alert | Should | Proposed | Damage must be noticed before the history expires |
| SEC-8 | Logins, sharing changes and deletions are logged | Should | Proposed | Needed to understand and undo an attack |
| SEC-9 | Login attempts are limited | Should | Proposed | The server is reachable from the internet |
| SEC-10 | Two-factor login is available for web access | Could | Proposed | Reduces the value of a stolen password |

### 4.7 Phones and web

| ID | Requirement | Priority | Source | Why |
|---|---|---|---|---|
| WEB-1 | Files can be browsed, downloaded and uploaded in a web browser | Should | Derived | Covers phones and other people's computers |
| WEB-2 | Photos have small previews | Should | Derived | Loading full photos is slow at 1 MB/s |
| WEB-3 | One login covers the Linux folder, web access and sharing | Should | Proposed | Separate accounts are easy to forget when revoking access |
| WEB-4 | Phone photos upload automatically | Could | Proposed | Common use, but you haven't asked for it |

### 4.8 Storage and operation

| ID | Requirement | Priority | Source | Why |
|---|---|---|---|---|
| OPS-1 | Handles at least 3 TB and several million files, with room to grow | Must | Derived | Current size and your estimate |
| OPS-2 | Handles single files of 10 GB and folders with thousands of files | Must | Stated | Both already exist |
| OPS-3 | Identical files are stored only once | Could | Stated | You were unsure. Savings are unknown and probably small for media |
| OPS-4 | Editing one copy never changes another | Must | Derived | Applies if deduplication is used |
| OPS-5 | Updates can be undone and don't endanger stored files | Should | Proposed | Updates are a common source of failures |
| OPS-6 | Low disk space, failed backups and storage errors trigger an alert | Should | Proposed | These problems otherwise stay hidden |
| OPS-7 | Existing software is preferred; build only what is missing | Should | Stated | Building was your fallback if nothing fits |
| OPS-8 | Software we build ourselves is written in Rust | Should | Stated | Your preference |

## 5. Speed targets

All values are proposed and should be measured under realistic conditions.

| Situation | Target |
|---|---|
| List a folder of 10,000 files whose listing is already local | Under 0.5 s |
| Open a cached file | Under 0.1 s |
| First connection with 3 million files at 1 MB/s | Opened folders appear within 1 s; complete list within 3 min |
| Start reading an uncached file at 50 ms, with an idle connection | Under 1 s |
| Save 1,000 files of 64 KiB at 50 ms, until the program finishes | Under 10 s |
| Start uploading a saved file while connected, with no other uploads waiting | Within 5 s |
| Show another user's change once it is uploaded | Within 5 s |
| Large remote transfer | At least 90% of the available speed |
| Large local transfer on gigabit Ethernet | At least 80 MB/s |

## 6. Failure tests

A solution must pass these with generated data before it handles real files. After each test, every file's checksum is compared.

| Test | Expected result | Covers |
|---|---|---|
| Cut the connection during uploads, at many different points | Old version stays intact; upload resumes or reports an error | SAFE-1, SAFE-2, SAFE-4, NET-6 |
| Kill the client or cut its power with changes pending | All changes reported as saved are still there and get uploaded | SAFE-3 |
| Keep many gigabytes pending for a day, with repeated restarts and lost connections | The status stays correct and everything is uploaded in the end | SAFE-3, FS-4, FS-7 |
| Edit, rename and delete files during their upload and while disconnected | Programs work normally; the server ends up with the latest version and never a mix | FS-11 |
| Revoke access or reach the storage limit with changes pending | The changes are kept, reported and can be saved elsewhere | SAFE-12 |
| Kill the server during uploads | Everything confirmed is intact | SAFE-2 |
| Fill the client's disk, then the server's | Clear errors, no damaged files, no pending changes removed | SAFE-1, CACHE-6 |
| Empty the client's cache or make the server's storage unavailable | Nothing is treated as deleted | SAFE-5 |
| Edit the same file on two clients at once | Both versions survive and the conflict is visible | SAFE-6 |
| Switch between local and remote during a write | The file is complete and correct | NET-4, NET-5 |
| Delete and encrypt everything one user can edit | All files can be restored, and an alert is sent | SAFE-7, SEC-5, SEC-7 |
| Access another user's files with a modified client | The server refuses | SEC-1 |
| Revoke a share, device or user during use | Access stops promptly, including through public links | SHARE-6, SEC-3, SEC-4 |
| Restore everything from backup to an empty server | All files match | SAFE-8, SAFE-10 |

A program can only rely on data surviving a power cut once the system has confirmed it as saved to disk. The test must respect that distinction.

## 7. Not planned

These limits keep the project focused. Leaving out Windows and macOS is confirmed; the others are proposed:

- Calendar, contacts, chat or online document editing
- Several people editing one document at the same time
- Several servers sharing the work, or automatic failover
- A Windows or macOS folder client
- Hiding file contents from the server's administrator
- Protecting files that a compromised user is allowed to read

## 8. Open questions

| # | Question | Why it matters |
|---|---|---|
| 1 | Can the server's 1 MB/s upload be improved, or could it be hosted elsewhere? | It is the biggest limit on remote use |
| 2 | How long must deleted and old versions be kept? | Damage must be discovered within that time; 90 days is a starting suggestion |
| 3 | How much recent work may be lost if the server is destroyed, and how quickly must it be back? | Determines how often to back up, and where |
| 4 | What do phones need: browsing, photo upload, or more? | A browser may be enough |
| 5 | May people you share with share the files onward? | Affects control over private files |
| 6 | Are the other four users ever local to the server? | If not, they always depend on the 1 MB/s connection |
| 7 | How much of the 3 TB is duplicated? | Shows whether deduplication is worthwhile |

## 9. Choosing a solution

1. Reject anything that fails a **Must**, unless a small addition can fix it.
2. Run the failure tests in section 6. A silent loss means rejection, whatever the other strengths.
3. Measure the speed targets at 3 ms, 50 ms and 1 MB/s, and locally.
4. Compare the remaining options by their **Should** requirements.
5. Build only the missing parts. Build a complete system only if no combination passes.
