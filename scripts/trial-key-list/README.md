# See a withdrawn model list on a test computer

Model Catalog can withdraw its model list, for example after its signing key was stolen.
This kit lets you do that to one Linux computer, so that you can check what your program
does then. It uses the real module and the real models. Only the signing key is a test key.

> **For test computers only.** The key that this kit trusts is public. Use a computer that
> you can throw away, and [put the ordinary program back](#put-the-ordinary-program-back)
> afterwards.

You need a Linux x64 computer that `ck setup` has installed, 1 GB of free disk space, and
these two programs:

- `ck-fusiform-trial`: Model Catalog's module. It reads its models from
  `http://127.0.0.1:8799/` instead of the internet, and trusts the test key.
- `trial-relay`: answers at that address. It hands on the real models from
  `https://models.cortexkit.io` and signs key lists for Model Catalog and for a trial
  build of the CortexKit service.

## Set it up

The commands assume that both programs are in the current folder. If `XDG_DATA_HOME` is
set, use `$XDG_DATA_HOME/cortexkit` instead of `~/.local/share/cortexkit` everywhere.

1. Keep the ordinary program, and put the trial program in its place:

   ```sh
   chmod +x ck-fusiform-trial trial-relay
   ck module stop fusiform
   cp ~/.local/share/cortexkit/bin/ck-fusiform ck-fusiform-ordinary
   install -m 755 ck-fusiform-trial ~/.local/share/cortexkit/bin/ck-fusiform
   ~/.local/share/cortexkit/bin/ck-fusiform --version
   ```

   The last line has to end in `trial`. `ck upgrade` can put the ordinary program back, so
   don't run it during the test, and check `--version` if something looks wrong.

2. Start the relay in a second terminal, as the same user, and leave it running:

   ```sh
   ./trial-relay serve
   ```

3. Start the module:

   ```sh
   ck module start fusiform
   ck health fusiform --verbose
   ```

   The health detail and the log (`ck module logs fusiform`) say `this is a trial build`.

The models are there after about a minute, because the trial program doesn't trust a model
list that the ordinary program stored before. It loads everything again, about 15 MB. A
computer without any stored models has them after 7 to 9 seconds.

## Change the state

Run these while everything is running. **While all is well, the module looks every ten
minutes, so a change from `verified` takes up to ten minutes to arrive.** In any other state
it looks once a minute. `ck module restart fusiform` makes it look at once. In the order `nothing`, `verified`, `replaced`,
`withdrawn` you see all four without starting over. Wait for each one to show first.

| Command | What it means |
| --- | --- |
| `./trial-relay nothing` | The model store doesn't answer. |
| `./trial-relay verified` | All is well. The relay starts with this. It also ends `nothing`. |
| `./trial-relay replaced` | The key was stolen, and a new key goes on from the last daily snapshot. |
| `./trial-relay withdrawn` | The key was stolen, and nothing replaces it. **This is final**, see [Start over](#start-over). |
| `./trial-relay withdrawn-daemon` | Only the CortexKit service's URL gets the withdrawal. See [Try a withdrawal known only to the service](#try-a-withdrawal-known-only-to-the-service). |
| `./trial-relay slow 4000` | Send at most 4000 kbit/s. `fast` ends that. |
| `./trial-relay status` | Say what is served now. |

To see the state, use any of these:

```sh
ck models status --json                                     # look at "trust"
cat ~/.local/share/cortexkit/fusiform/catalog-trust.json    # the same without "proof_pending"
ck models get --provider anthropic                          # what a reader gets
```

Your program should check the file, or `trust` in `catalog.status`. Health is `degraded`
and gives the reason while the list is withdrawn, but it is `degraded` for other reasons too.

### `verified`

- `trust`: `"state": "verified"`, an `id`, and `key_list_seq`, the number of the key list.
- `catalog.get` answers, and its `trust_id` is that `id`.

### `withdrawn`

- `trust`: `"state": "withdrawn"`, a new `id`, `"proof_pending": false`, and a `reason`
  such as `applied release 1194: its signer "models-1" is closed without a cutoff in
  key-list sequence 3; waiting for a newer list`.
- `catalog.get` and the other data tools refuse with the code `catalog_withdrawn`.
  `catalog.status` still answers. The `detail` of the refusal is what the file says:

  ```json
  {"trust": {"format": "cortexkit-catalog-trust/v1", "state": "withdrawn",
             "id": "ff1933ad1ce56f80bcb7b2e4adb62da7", "since_ms": 1798223478730,
             "key_list_seq": 3, "reason": "applied release 1194: …"}}
  ```

- It stays like this, also after a restart of the module.
- Your program has to stop using the models it has, and must not fall back to a table of
  its own.

### `replaced`

First the same as `withdrawn`, with `"proof_pending": true` and a `reason` that ends in
`the approved history is installed instead`. The module then loads the list again by
itself. After about a minute it is `verified` with another new `id`.

- What you read before belongs to the old `id`. Throw it away and read again.
- The release number goes **down**, for example from 1194 to 1166. This is right: the
  releases after the last daily snapshot no longer count. It stays there, because the
  relay publishes no new releases with the second key.

### `nothing`

- On a computer that has models, nothing changes for readers. Health says that the store
  doesn't answer.
- On a new computer, `trust` has `"state": "first_release_pending"`, and `catalog.get`
  refuses with the code `unavailable` and `waiting for a signing key list`. This isn't a
  withdrawal: your program may use a table of its own meanwhile.

To see this state on a computer that already has models, run `./trial-relay nothing`, stop
the module, delete its data and its record in the vault, and start it again:

```sh
ck module stop fusiform
rm -r ~/.local/share/cortexkit/fusiform
ck auth module-secret delete --module fusiform --name applied-catalog --confirm fusiform:applied-catalog
ck module start fusiform
```

`--confirm` names the record again. Without it the command asks you to type the name, and
without a terminal it refuses, so the ordinary program stays withdrawn.
This also deletes your own grades and corrections on this computer.

### The event on the message bus

After each change to `withdrawn` or `verified`, the module writes the file and then
publishes `ck.<account>.event.fusiform.catalog_trust.v1`:

```json
{"state": "withdrawn", "id": "ff1933ad1ce56f80bcb7b2e4adb62da7"}
```

It only wakes your program. Read the file or `catalog.status` then, and also look there
from time to time, because an event can be lost. `catalog_changed` is published too.

## How long it takes

Measured on 2026-12-25 on Linux computers with 4 processors (rows marked *) and 2, with
these programs and the real models. A small program stood in for the CortexKit service and
its vault, and asked ten times a second.

| Change | Until it shows | What `catalog.get` answered meanwhile |
| --- | --- | --- |
| New computer, `nothing` for 70 s | – | `unavailable` all the time |
| `nothing` → `verified`, new computer * | 57 s: 50 s until the module looked again, then 7 s to load | `unavailable` |
| New computer, `verified` from the start * | 7.0 to 8.8 s in five tries; the history after 81 s and 92 s, same `id` | `unavailable`, then the models |
| The same before the module could start without the history * | 72 s and 75 s | `unavailable` |
| The same with `slow 4000` * | 9 s; the history after 114 s | `unavailable`, then the models |
| New computer that starts after `replaced` * | 74 s, because the new key hasn't signed a snapshot | `unavailable` |
| Restart while the history is loading * | 6.7 s and 9.0 s, new `id`; the history after 91 s | `unavailable`, then the models |
| `verified` → `nothing` for 70 s | – | the models, as before |
| `verified` → `replaced` | withdrawn after 44 s, back after 110 s; in a second try after 3 s and 56 s | the models, then `catalog_withdrawn` until the models were back |
| `verified` → `replaced`, on a new computer after its history came * | withdrawn after 39 s, back after 117 s | the models, then `catalog_withdrawn` until the models were back |
| `verified` → `replaced`, while the history is still loading * | withdrawn after 56 s, back after 126 s | the same |
| `verified` → `withdrawn` | 53 s and 54 s | the models, then `catalog_withdrawn` |
| `verified` → `withdrawn`, while the history is still loading * | 62 s | the models, then `catalog_withdrawn` |
| `replaced` → `withdrawn` | 1.4 s, because the module was about to look; 56 s in two later tries * | the models, then `catalog_withdrawn` |
| Restart while withdrawn | 0.3 s | `catalog_withdrawn` |
| Restart while verified | 1.0 s, same `id` | `unavailable` |
| Trial program in place of the ordinary one | 53 s, new `id` | `unavailable`, while the file still said `verified` with the old `id` |

Three things that a program can trip over:

- The file changes up to 0.3 s before `catalog.get` does. So right after the first
  `verified`, `catalog.get` can still say `unavailable` for a moment. Try again.
- While the history is loading, the module looks for a new key list only when that is done,
  so a change can take about 90 seconds instead of 60. `catalog.status` says
  `"history_loading": true`, and dated reads, histories and writes answer `unavailable`.
- If you run `withdrawn` while the module is still loading after `replaced`, the state goes
  from `withdrawn` to `withdrawn`: the same `id`, no event, another `reason`, and
  `proof_pending` becomes `false`.

Not tried: a real CortexKit service with its real vault, the event on a real message bus,
and the `ck` commands on this page. They come from the sources of those programs.

## Start over

A key that was stolen never becomes good again, so `verified` is refused after `replaced`,
`withdrawn` or `withdrawn-daemon`. `./trial-relay reset` starts a new list, but a computer
that already learned of the compromise refuses it, as it should. Make Model Catalog forget
the old list:

```sh
ck module stop fusiform
./trial-relay reset
rm ~/.local/share/cortexkit/fusiform/catalog-state.json
rm ~/.local/share/cortexkit/fusiform/catalog-trust.json
ck auth module-secret delete --module fusiform --name applied-catalog --confirm fusiform:applied-catalog
ck module start fusiform
```

`ck auth module-secret list --module fusiform` shows
whether the record is still in the vault. The models are
back after 51 to 73 seconds, with a new `id`.

Without deleting the record in the vault, it seems to work and then doesn't: after
`replaced`, the module knows from the record which releases were refused, and stays at the
old release with `a signed history has refuted` in its health.

## Put the ordinary program back

```sh
ck module stop fusiform
install -m 755 ck-fusiform-ordinary ~/.local/share/cortexkit/bin/ck-fusiform
rm -f ~/.local/share/cortexkit/fusiform/catalog-trust.json
rm -f ~/.local/share/cortexkit/fusiform/catalog-trust-record.json
rm -f ~/.local/share/cortexkit/fusiform/catalog-state.json
ck auth module-secret delete --module fusiform --name applied-catalog --confirm fusiform:applied-catalog
ck module start fusiform
~/.local/share/cortexkit/bin/ck-fusiform --version
```

Then stop the relay with Ctrl+C and delete `~/.local/state/ck-trial-relay.json`.

The record in the vault doesn't matter to the ordinary program; deleting it only tidies up.

**Delete all three files before the start.** The ordinary program never ends a withdrawal
that it finds there, and it copies it into `catalog-trust-record.json`. With the files gone,
the models were back after 0.3 s and at the newest release after 3 s.

## Try a withdrawal known only to the service

The module also accepts a key list from the CortexKit service (`ck-subc`), and takes the
newer of the two. To test this, use a build of the service that trusts the kit's test root.
Give that build sequence 1 as its built-in list:

```sh
./trial-relay first-list > first-list.json
```

`first-list` writes just the signed envelope, byte for byte what a fresh relay serves.
It doesn't use or change the relay's saved state. Use the same version of the kit to
produce the file and to run the relay: two different lists with sequence 1 conflict.
For a new trial service, start with a fresh relay state file, not one from an earlier kit.

Point the trial service's key-list fetch at `http://127.0.0.1:8799/daemon/cortexkit-keys.json`.
It normally serves the same list as Model Catalog's `/.well-known/cortexkit-keys.json`.
Both lists retain the published keys for other purposes, including the service's
release-index key.

Once the relay is serving `verified`, run `./trial-relay withdrawn-daemon`. The service
URL now serves a higher sequence that names the real model key as compromised. The
Model Catalog URL and the model head stay as they were. Model Catalog can learn of
the withdrawal from the service even though the relay's catalog URL hasn't changed.

`withdrawn` and `replaced` publish to both URLs again at a higher sequence. `replaced`
names the real key as compromised and adds the replacement key. `verified` refuses to
make the compromised key active again. `reset` serves a newer verified list on both
URLs; start with fresh trial trust state in the service too if it already learned of
the compromise.

## A new computer with the ordinary program

**The first seconds.** Until it has models, the module answers `unavailable` with
`Model Catalog is downloading its first catalog; try again shortly`
(`FIRST_CATALOG_PENDING` in `crates/fusiform-module/src/lib.rs`). For the first 0.1 to
0.4 seconds, before its database is open, it is `fusiform has no store open; no catalog can
be read`, also from `catalog.status`. `trust` is `first_release_pending`. The first models
came after 5.7 seconds in this measurement, and after 6 to 10 seconds in earlier ones on a
good line. The price history follows (`docs/operations.md`, "The first start").

**Without internet from the first start on.** It stays that way: the same `unavailable` and
`first_release_pending`, for as long as there is no internet. The module tries once a
minute, without longer pauses (`RETRY_INTERVAL_MS` in
`crates/fusiform-module/src/store_poll.rs`; four tries in 200 seconds when measured), so the
models come within about a minute after the internet is there. Readers may use a table of
their own until then (`docs/wire-contract.md`, "Catalog trust file and read envelopes").

**With a key list, a new computer is as fast.** The first models came after 7.0 to 8.8
seconds in this measurement. The trial program shows this already, and the ordinary program
will do the same once it uses a key list. It needs a list in which every key that signed the
current models is still active. Otherwise nothing is served until the whole history is
there, 74 seconds in this measurement: for example on a computer that is set up after a
theft, until the new key has signed a snapshot. `docs/backup-and-restore.md`, section 5,
has all the conditions, and `crates/fusiform-module/src/store_poll/early.rs` checks them.

## For maintainers

Build both programs on Linux x64 from a clean checkout. The result is in
`dist/trial-key-list/`:

```sh
scripts/trial-key-list/build.sh
```

They are behind the Cargo feature `trial-key-list`. `scripts/release-build.sh`,
`scripts/stage.sh` and the release workflow (`scripts/release/assets.py`) refuse a program
whose `--version` says `trial`, and `crates/fusiform-module/tests/trial_build.rs` checks that
the ordinary program contains neither the relay's address nor the test key.

To take the program through the states without a CortexKit installation:

```sh
cargo build -p fusiform-module --example store-rehearsal
trial-relay serve &
target/debug/examples/store-rehearsal --trial <empty folder> \
  start=dist/trial-key-list/ck-fusiform-trial until=served hold=100 \
  'sh=trial-relay replaced' until=catalog_withdrawn until=served \
  'sh=trial-relay withdrawn' until=catalog_withdrawn hold=70
```

The first `hold` gives a new computer the time to load its history, and `catalog.status`
says `history loading` or `history complete`. Without it, `replaced` closes the key while
the history is still loading. For another run, call `trial-relay reset` and give
`store-rehearsal` another empty folder.
