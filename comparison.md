# Comparison with existing software

Status: 24 December 2026. Compares existing software with [requirements.md](requirements.md).

## 1. Result

**Nothing we examined meets every Must.** Each candidate fails at least one that a small addition cannot fix.

- **Closest complete product:** Seafile with SeaDrive. It covers the most features but fails on data safety, the most important requirement.
- **Best model for our own design:** dotfs. Its server and protocol already do much of what we need for safe uploads. It is only five weeks old, and its Linux folder and sharing would need substantial work.
- **Best source of ideas and tests for the Linux folder:** gMountie.

**Decision:** build our own client and server in Rust, using dotfs as a reference. dotfs itself is written in Go. [design.md](design.md) describes how.

## 2. How to read this

This comparison is based on documentation, bug reports and, for dotfs, gMountie and copyparty, parts of the source code. **Nothing was installed or tested.**

| Mark | Meaning |
|---|---|
| ✅ | Documented or seen in the code |
| 🟡 | Partly, or with an important limitation |
| ❌ | Missing, or fails the requirement |
| ❔ | Not checked or unclear |
| – | Depends on the server or storage it is combined with |
| † | General knowledge, not checked for this comparison |

The tables cover the requirements that separate the candidates, not all of them. Section 7 covers those that no file server solves alone.

## 3. Candidates

| Candidate | What it is | State |
|---|---|---|
| [Seafile](https://github.com/haiwen/seahub) + [SeaDrive](https://github.com/haiwen/seadrive-fuse) | File server with an on-demand folder | Established; the Linux client is open source (GPL-3.0) |
| [Nextcloud](https://github.com/nextcloud/desktop) | Collaboration suite with file sync | Established; on-demand files on Linux are new |
| [OpenCloud](https://github.com/opencloud-eu/opencloud) | File server with sync, forked from ownCloud | Active |
| [ownCloud Infinite Scale](https://github.com/owncloud/ocis) | File server with sync | Active |
| [copyparty](https://github.com/9001/copyparty) | Web file server | Active, very popular (MIT) |
| [Syncthing](https://syncthing.net) | Sync between devices, no central server | Established |
| [dotfs](https://github.com/progrium/dotfs) | Sync server, protocol and on-demand folder | Created 19 November 2026, 7 commits, 3 stars, no releases (MIT) |
| [gMountie](https://github.com/gMountie/gMountie) | Network folder for the internet | Alpha, 6 stars (Apache-2.0) |
| [rclone mount](https://rclone.org/commands/rclone_mount/) | Folder on top of many storage types | Established |
| [JuiceFS Community](https://github.com/juicedata/juicefs) | Distributed file system | Established (Apache-2.0) |
| [Cloudfuse](https://github.com/Seagate/cloudfuse) | Folder on top of cloud storage | Active (MIT) |
| NFS / SMB | Classic network folders | Decades old |

## 4. Candidates with an on-demand or network folder

| Requirement | Seafile + SeaDrive | dotfs | gMountie | rclone mount | JuiceFS | Cloudfuse | NFS / SMB |
|---|---|---|---|---|---|---|---|
| **Data safety** | | | | | | | |
| No known silent loss (SAFE-1) | ❌ | ❔ too new | 🟡 alpha | ❌ | ❔ | ❌ | 🟡 mature† |
| Content checked before confirming (SAFE-2) | ❌ web uploads | ✅ | ❔ | – | ❌ with write cache | ❔ | ❌† |
| Pending changes survive and still upload (SAFE-3) | 🟡 | ❌ kept, but not uploaded after a restart | 🟡 experimental | ✅ | 🟡 | 🟡 | ❌ nothing pending |
| Both versions kept in a conflict (SAFE-6) | ✅ | ✅ | ❌ last one wins | ❌ | ❔ | ❌ last one wins | ❌† |
| Refused changes kept (SAFE-12) | 🟡 | 🟡 | 🟡 experimental | ❔ | ❔ | ❔ | ❌ |
| Normal files on the server (SAFE-11) | ❌† | ✅ | ✅ | – | ❌ | – | ✅ |
| **Linux folder** | | | | | | | |
| All files listed (FS-2) | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| Nearly instant listing (FS-5) | ❔ | ✅ | 🟡 after the first visit | 🟡 | 🟡 | 🟡 | ❌ over the internet† |
| Saving doesn't wait for the network (FS-4) | ✅ | ❌ | 🟡 experimental | ✅ | 🟡 | 🟡 | ❌ |
| Reads parts of large files (FS-6) | ❔ | ❌ | ✅ | ✅ | ✅ | ❔ | ✅ |
| Clear pending status (FS-7) | 🟡 | ❌ | ✅ | ❔ | 🟡 | ❔ | – |
| Pending files fully usable (FS-11) | ❔ | 🟡 | ❌ | ❔ | ❌ | 🟡 | ❌ |
| Cache policy (CACHE-2) | 🟡 | 🟡 | 🟡 | ✅ | ✅ | 🟡 | ❌ |
| **Users and sharing** | | | | | | | |
| Users share by themselves (SHARE-2) | ✅† | ❌ | 🟡 | – | ❌ | ❌ | ❌ |
| Public links (SHARE-7) | ✅ | ❌ | ❌ | – | ❌ | ❌ | ❌ |
| Server checks permissions (SEC-1) | ✅† | ✅ | ✅ | – | ❌ | – | 🟡† |

## 5. File suites and sync tools

| Requirement | Nextcloud | OpenCloud | ownCloud | copyparty | Syncthing |
|---|---|---|---|---|---|
| No known silent loss (SAFE-1) | ❔ | ❌ | ❔ | ❔ | ❔ |
| Both versions kept in a conflict (SAFE-6) | ✅† | ✅† | ✅† | ❔ | ✅† |
| Normal files on the server (SAFE-11) | ✅ | ✅ | ❌ | ✅ | ✅ |
| On-demand Linux folder (FS-1 to FS-3) | 🟡 early preview | ❌ planned | ❌ not planned as of October 2025 | ❌ own client is read-only | ❌ full copies† |
| Reads parts of large files (FS-6) | ❌ | – | – | ✅ in the browser† | – |
| Saving doesn't wait for the network (FS-4) | ✅† | ✅† synced folders | ✅† synced folders | ❌ | ✅ |
| Everyday speed (NET-1) | ❌ your experience | 🟡 faster in one test | ❔ | ❔ | ❔ |
| Users share by themselves (SHARE-2) | ✅† | ✅† | ✅† | 🟡 links only | ❌ no user accounts† |
| Public links (SHARE-7) | ✅† | ✅† | ✅† | ✅ | ❌† |
| Web access (WEB-1) | ✅† | ✅ | ✅ | ✅ | ❌† |

## 6. Findings

### Seafile + SeaDrive

The closest feature match, ruled out for data safety.

- **Interrupted web uploads can become files full of zeros.** The server reported success, and its integrity check found nothing ([confirmed report](https://github.com/haiwen/seahub/issues/9588)). The maintainer promised an improvement but mainly blamed a proxy timeout. We haven't checked whether it has been released.
- **Changes refused by the server were lost.** A Mac user lost several days of work after changes failed with a permission error and the account was removed ([report from 2023](https://forum.seafile.com/t/seadrive-3-0-6-on-mac-non-synced-files-gone-after-log-out-and-log-in/18789)). The developers said they would change this.
- A bug that deleted files before their upload has [since been fixed](https://github.com/haiwen/seafile-client/issues/1446).

These bugs don't all affect the Linux client. They do show that success is reported or data discarded without enough checks.

### Nextcloud

- On-demand files on Linux arrived in version 35. The project itself [calls them an early preview](https://github.com/nextcloud/desktop/pull/10635), recommended only with proper backups.
- They use [OpenVFS](https://github.com/opencloud-eu/openvfs), which downloads a file completely before opening it. That rules out streaming large movies over 1 MB/s.
- There are open bugs, including [long freezes](https://github.com/nextcloud/desktop/issues/11371).
- In [one independent test](https://computingforgeeks.com/opencloud-vs-owncloud-vs-nextcloud/), uploading 1,000 small files took 511 s, compared with 168 s for OpenCloud.

### OpenCloud

- On-demand files on Linux are [still planned](https://github.com/opencloud-eu/Roadmap/issues/51).
- Uploads could be [confirmed and then lost](https://github.com/opencloud-eu/reva/issues/1106) when its disk watcher was enabled.
- A user reported [mass deletions by clients](https://github.com/opencloud-eu/opencloud/issues/2971).

### ownCloud

- A developer said in October 2025 that on-demand files on Linux were [not planned](https://central.owncloud.org/t/virtual-file-system-going-away/64744).
- Files are stored in an internal format and can't be read without ownCloud.

### copyparty

- Good for web access, phones and public links.
- [Shares are links](https://github.com/9001/copyparty#shares), not folders shared with chosen users. They allow reading and uploading, but not deleting or renaming.
- Its own Linux folder is read-only. For writing it recommends rclone.

### Syncthing

- Has no central server with users, sharing or public links, and keeps full copies of synced folders. That doesn't suit 3 TB on laptops.

### dotfs

A surprise find that matches our idea closely. We read parts of its code.

**What it already does**
- Loads the complete file list at once and then follows changes, so browsing needs no network.
- Uploads into a separate area, resumes after interruptions, checks the full content, writes it to disk and only then replaces the old file.
- Replaces a file only if it is still the version the client started from. Otherwise both versions are kept.
- Never treats a removed file as deleted if someone has changed it in the meantime.
- Stores normal files on the server and skips uploads of content the user already has there.
- Includes tests that kill the server in the middle of a change.

**What is missing**
- **Closing a file waits for the upload** while connected ([code](https://github.com/progrium/dotfs/blob/main/mount/write.go)).
- **After a restart, pending changes are only moved to an `unsaved` folder**, not uploaded. Creating folders, and renaming or deleting uploaded files, needs a connection.
- Files are downloaded completely before opening.
- Users cannot share, and there are no public links, web interface or old versions.
- There is no status display.

**Main risk:** it is very new, has essentially one author, and its notes say it hasn't been measured over a real network. It is written in Go, so our Rust version reuses its ideas, not its code.

### gMountie

- Strong at reading large files over slow connections, with [server-side permissions](https://github.com/gMountie/gMountie/blob/HEAD/docs/design/identity-and-permissions.md).
- Pending uploads need its [experimental write cache](https://github.com/gMountie/gMountie/blob/HEAD/docs/client/config.md), which is meant for one writing client per volume.
- Without locks, [the last write wins](https://github.com/gMountie/gMountie/blob/HEAD/docs/limitations.md), and offline use is not planned.
- Its stress tests and simulated slow connections are worth reusing.

### rclone mount

- Has a good cache, partial reads and pending uploads that [continue after a restart](https://rclone.org/commands/rclone_mount/#vfs-file-caching).
- Can save [runs of zeros](https://github.com/rclone/rclone/issues/10698) if another program opens a file while it is being written. The checksum still matches, because the zeros are already in the local copy.
- Can [overwrite someone else's changes](https://github.com/rclone/rclone/issues/9873).

### JuiceFS Community

- Permissions are [checked by the client](https://juicefs.com/en/blog/release-notes/juicefs-1-3-integrates-apache-ranger-access-control), so a compromised device could bypass them.
- With its write cache, a file appears to others before its content is uploaded. They [get errors when reading it](https://juicefs.com/docs/community/guide/cache/#client-write-data-cache).

### Cloudfuse

- Supports offline reading and writing, but [the last write wins without any conflict detection](https://github.com/Seagate/cloudfuse/blob/main/component/file_cache/OfflineAccess.md). It advises against several clients using the same files.

### NFS / SMB

- Mature, but every save waits for the server, and nothing can stay pending. Many small operations are slow over the internet.†

## 7. What no candidate solves alone

These need separate measures, whichever file server is used:

| Requirement | Solution |
|---|---|
| History that users cannot delete (SAFE-7, SEC-5) | Protected ZFS snapshots |
| Backup that a compromised server cannot delete (SAFE-8) | A second machine that fetches the data itself |
| Regular corruption checks (SAFE-9) | ZFS scrubs; repair needs a second copy |
| Slow first download at 1 MB/s | A faster connection, or loading files while local to the server |

## 8. Combinations

| Combination | Why it isn't enough |
|---|---|
| gMountie + copyparty | Pending uploads are unsafe with several users. Accounts are separate |
| rclone + copyparty | rclone's data-loss bugs, and no shared folders |
| SeaDrive with a different server | SeaDrive is built for Seafile's own server and protocol |
| OpenCloud or Nextcloud + gMountie on the same files | Two programs manage the same files with separate permissions. OpenCloud lost uploads in a similar setup |
| dotfs as server + our own Rust client | Possible, but file IDs, sharing, old versions and partial reads would change the server heavily too. We would maintain two languages |

## 9. Lessons for our design

| Seen in | Lesson |
|---|---|
| Seafile | Never accept a file unless its full content has been checked |
| Seafile | A refused change must stay with the user, even if the account is removed |
| OpenCloud | Only one program may manage the stored files |
| OpenCloud | A client's missing files must never cause deletions on the server |
| rclone | Checksums don't help if the local copy is already wrong. Tests must compare with what the program actually wrote |
| rclone, Cloudfuse | Check the version on every change, or someone's work gets overwritten |
| JuiceFS | Show a new file to others only once its content has arrived |
| gMountie | Simulated slow and broken connections find real bugs |
| dotfs | Upload separately, check, then replace in one step |

## 10. Limits of this comparison

- Nothing was tested. Products marked ✅ may still fail our tests.
- "❔ Not checked" is not a good sign, only missing knowledge.
- Open bug reports are easier to find for popular projects. Few reports about dotfs or gMountie mainly show that few people use them.
- We searched broadly but cannot rule out an unknown candidate.
- Several projects are changing quickly. The findings should be checked again before the final decision.
