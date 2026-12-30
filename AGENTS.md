# Working on this project

- `goals.md`: what we want and what not. `requirements.md`: what we need and why. `design.md`: how it works. `backlog.md`: what is still to do.
- **Read `backlog.md` before starting work, and follow its rules.** Sort new inbox entries first, and move the item you start to Now.
- Add bugs, gaps and ideas you come across to the backlog at once, instead of only mentioning them in chat.
- Delete a finished item in the same commit that finishes it, and name its number there.
- Something new that conflicts with a non-goal in `goals.md` needs Daniel's decision first. If one is made, write it down there with its reason.
- Never lose saved data: the rules in `design.md`, section 2, come before everything else.
- Use generated test data only, never real files.
- The tests need a disk with instant copies (Btrfs or XFS). If `target` isn't on one, set `INSTANT_COPIES` to a folder that is.
- **Quality comes before features.** `core`, `storage` and `server` must be flawless; the rules are under "Quality" in `design.md`. The server never trusts a client.
- Run `just check` before every commit, `just simulate` after changes to `core`, `just proxy` after changes to the connection, and `just power` after changes to anything that writes to a disk. A few minutes each are enough here: GitHub runs the long versions every night and all planted bugs every Saturday (`gh run list`). Look at these results before starting something new.
- Commits are small and self-contained, with [conventional](https://www.conventionalcommits.org) messages, e.g. `fix(client): keep pending files after a crash (52)`. Each one passes the checks on its own.
- Everything goes through a pull request, and nobody can push to `master` past it. Once `check` and `tested` are green: `git merge --ff-only <branch>` on `master`, then push, so the tested commits stay as they are. If `tested` fails, read which line or mistake no test notices, and write a test; an exception needs a reason that is true.
- A bug gets a test that fails before the fix. Check that new tests can fail. If the bug could come back, add it to `planted`.
- Keep what was written to test or measure something: as a test, as an ignored measurement, or as a planted bug in `planted`. If it can't stay runnable, `design.md` says what was measured, how, and the result.
