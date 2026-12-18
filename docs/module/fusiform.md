# Model Catalog

Model Catalog (module id `fusiform`) is the list of AI models your CortexKit agents can use. For each model at each provider, it says what the model can do, what it costs and what limits apply. It also keeps the full history of every price, so past usage can be valued at the price that applied at the time. It reads a signed online catalog and answers the other modules' questions about models. It never sends a model request itself.

## What it does

- **Lists models and their facts.** It lists every model at every provider, with its context and output limits, capabilities (reasoning, tool use, structured output, image and file input), reasoning effort levels, endpoint protocol, and attachment limits (images per request, bytes per image and per request, accepted file formats).
- **Keeps prices and their history.** It keeps input, output, cache, reasoning, audio and per-unit media prices, with every change dated. A read can ask for the catalog as it was at any past instant.
- **Holds subscription plan prices.** For example, ChatGPT Plus and Pro or Claude Max: the monthly list price, the included speed tiers, and how much usage a plan gives compared with paying by key.
- **Holds quality grades and workload settings.** These are hand-set quality grades for each model, the default and minimum reasoning effort for each kind of work, and marks that take a model out of automatic routing.
- **Tells billing apart by sign-in method.** The same model can cost a different amount with an API key than with a subscription sign-in.

Several modules use it:

- **AI Model Routing** picks models by grade, capability and price.
- **Model Runner** and **Third-Party Harnesses** use the endpoint facts, reasoning defaults and attachment limits.
- **Spending Tracker** values each call at the price in force at that time.
- **Chat Views** and the desktop and phone apps show model names and attachment limits.
- **Voice and Media** uses the prices of speech, transcription, image and video engines.

## How to use it

You don't need to set anything up. Model Catalog starts with the rest of CortexKit, reads the online catalog, and keeps itself current. To look at the catalog yourself, use `ck models`:

```
ck models status
ck models get --provider anthropic --model claude-opus-5-5
ck models get --model openai/gpt-6.2-sol --rates
ck models history --model openai/gpt-6.2-sol --fact rate.input
ck models plan-prices --provider openai
```

`ck models get --at <epoch-ms>` reads the catalog as it was at a past instant. `--include-retired` also lists models the providers stopped offering.

To change how routing treats a model on this computer, set your own grade or take the model out of routing. These commands preview by default and change nothing until you add `--commit`:

```
ck models grade openai/gpt-6.2-sol --elo 2000 --eq 1700 --reason "my own ranking"
ck models decommission openai/gpt-6.1-sol --reason "replaced by 6.2"
ck models restore openai/gpt-6.1-sol --reason "needed again"
```

Your own grades and marks apply only on this computer. Replies label them as yours, and they are never sent to the online catalog.

## Features

- **Signed online catalog.** Model Catalog reads `https://models.cortexkit.io`, checks every release against the catalog's built-in signing key, and applies only releases that pass. It checks for new releases every minute.
- **Keeps working offline after the first download.** On a fresh install, catalog reads and writes return `unavailable` while Model Catalog downloads and verifies its first catalog. That can take a minute or more. `ck models status` and `ck health` still answer. After the first download, Model Catalog keeps serving the last verified release if the network goes away.
- **Full price history.** Every change is kept, and nothing is overwritten. History reaches back to 12 August 2026.
- **Forward compatible.** When a newer release holds an entry this version does not understand, it skips that whole entry and keeps updating. It never serves part of an entry. `ck models status` reports skips in the curation in use. A later version rebuilds what it skipped, including historical curation.
- **Change notices.** When the catalog changes, it sends a short notice on the CortexKit message bus, so other modules refresh at once instead of on their next check.
- **Platforms.** It works the same on macOS, Linux and Windows. CortexKit chooses where its data is stored on each system.

## Security

- **Network.** It connects only to `https://models.cortexkit.io`. It sends no data about you or your usage, only requests for catalog releases.
- **Integrity.** A release that fails its signature, hash or order check is refused, and the last good catalog keeps serving. A refused release shows in `ck models status` and in health.
- **Credentials.** It holds no API keys, sign-ins or other secrets. It never sends a model request.
- **Endpoint addresses.** The catalog states each provider's endpoint, but Model Catalog never sends anything there. Model Runner and Third-Party Harnesses send your provider keys only to the hosts the Credential Vault allows for each key, so a wrong address in the catalog cannot send a key elsewhere.
- **Storage.** It keeps one SQLite database in its data folder, with the catalog history, the signed releases it applied, and your own grades and marks. Backup and Restore includes this database.
- **Approvals.** It asks for none. The commands that change your own records preview by default and need `--commit`.
- **Access.** CortexKit decides which modules may call it. It does not accept calls from automations.
- **Known limits.** Prices and limits are what providers publish. A missing value means unknown, never free or unlimited. A provider can change a price before the catalog does; the change then reaches the catalog when the online catalog is next updated.

## Settings

Model Catalog needs no settings. You can change its catalog source in CortexKit
Settings. The daemon manages the per-user settings file:

- **macOS:** `~/.config/cortexkit/fusiform.jsonc`
- **Linux:** `$XDG_CONFIG_HOME/cortexkit/fusiform.jsonc`, or `~/.config/cortexkit/fusiform.jsonc` when `XDG_CONFIG_HOME` is not set
- **Windows:** `%APPDATA%\cortexkit\fusiform.jsonc`

Unknown settings and invalid values are refused. Restart Model Catalog to use a
changed source; the running poller keeps its original source until then. An
older daemon without managed settings lets Model Catalog read the same file at
start, and an invalid file prevents its catalog store from opening.

### `/source`

The signed catalog to read. Without the file or this setting, it reads the official catalog, `https://models.cortexkit.io`, and trusts only that catalog's signing key, `models-1`. Change it only to read a catalog you run yourself. Your agents then use the prices, limits and endpoint facts from that catalog.

### `/source/mode`

Must be `store`. The old `models_dev` mode was removed. If your file still names it, delete the file to use the official catalog.

### `/source/url`

The catalog's HTTP or HTTPS base address, without a user name, password, query or fragment.

### `/source/keys/kid`

The key ID of one signing key to trust. `/source/keys` is a list, and each entry has a key ID and a public key. IDs must not repeat, and the list must not be empty.

### `/source/keys/public_key`

The public key that goes with that key ID. A release signed with a key that is not in the list is refused.

## Commands

Run `ck models --help` for the command list and `ck models <verb> --help`
for the options for that command. `-h` also works, and no daemon is needed
to display help.

- `ck models status`: recent catalog updates, catalog version, model counts, and skipped entries.
- `ck models get`: read the catalog, for all providers, one provider or one model, now or at a past instant (`--at`), or for a sign-in method (`--auth-method`).
- `ck models history`: every recorded change of one fact for one model.
- `ck models plan-prices`: subscription plan prices, with their sources.
- `ck models grades` and `ck models marks`: current grades and decommission marks.
- `ck models grade`, `withdraw-grade`, `workload`, `decommission`, `restore`: your own grades, workload settings and routing marks on this computer.
- `ck models correct`, `mark-artifact`, `retract-artifact`: record that past catalog history was wrong. These are for maintainers and are rarely needed.

Every command listed above accepts `--json` to print its structured reply
instead of the human-readable summary. The `ck models help` shortcut prints
only text and does not accept `--json`.

On `get`, `history`, and `correct`, use `--model <provider>/<model>` or
`--provider <id> --model <id>`. A model key splits at the first slash, so
`cloudflare-workers-ai/@cf/cloudflare/clef` keeps `@cf/cloudflare/clef` as the
model ID. Use the full key when the model ID itself contains a slash. If you also
pass `--provider` with a model key, it must match the key's provider.

## Doctor checks

`ck doctor` can check Model Catalog's on-disk files without the daemon. It
reports a missing database, a schema that needs a newer Model Catalog build,
invalid catalog source settings, a missing or unreadable backup descriptor,
and a models.dev database that was moved aside. It also reports when no
signed release has been applied yet or the last applied release is more than
24 hours old. That age is not the time of the last successful online check;
use `ck models status` for live information.

The checks don't change files or apply fixes. If SQLite sidecars are present,
the database checks are skipped; stop Model Catalog normally and rerun them.
The full check also looks for database corruption. To rebuild from the online
catalog, stop Model Catalog, move `store.db` aside, then start Model Catalog
again. The rebuilt database will not contain your local `ck models grade` and
`ck models decommission` overrides. To recover a separate copy instead, open
Backup & Restore in Alfonso Desktop, choose a restore point, and select
**Restore…** beside the database. That does not replace the live database.

## Troubleshooting

`ck health fusiform` gives its live status. It reports **degraded** when it can still answer but something needs a look:

- **"published head was last verified N minutes ago" or "N consecutive published store poll failures".** It can't reach the online catalog. Check the network. The last good catalog keeps serving.
- **"waiting for verified store head".** It has just started, or has not reached the online catalog yet.
- **"the published store poll loop has had no activity".** Restart the module.
- **The message bus has been unreachable for a minute.** Other modules then refresh on their own schedule instead of at once.
- **The backup descriptor could not be written.** Backups may miss the catalog database until this is fixed.
- **"store quick_check returned: …".** The database check at start found a problem. It keeps serving. Restore the database from a backup if the damage is confirmed.

It reports **failing** only when its database could not be opened, and then it answers no reads.

If a model you expect is missing, check `ck models get --provider <id> --include-retired`. A model shown as `absent` was withdrawn by its provider.
