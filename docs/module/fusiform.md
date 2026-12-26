# Model Catalog

Model Catalog keeps track of which AI models your CortexKit agents can use, what each model can do, what it costs and what limits apply. It knows this for each model at each provider, and it keeps the full history of every price, so past usage can be valued at the price that applied at the time. It reads a signed online catalog and answers the other modules' questions about models. It never sends a model request itself.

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
- **Keeps working offline after the first download.** On a fresh install, current models and prices are there after a few seconds. The price history follows in the background, which can take a few minutes. Until then, prices for a past date, histories, your own grades and marks, and models that aren't in the current list answer `unavailable`. `ck models status` says that the history is still loading. After the first download, Model Catalog keeps serving the last verified release if the network goes away.
- **Full price history.** Every change is kept, and nothing is overwritten. History reaches back to 12 August 2026.
- **Forward compatible.** When a newer release holds an entry this version does not understand, it skips that whole entry and keeps updating. It never serves part of an entry. `ck models status` reports skips in the curation in use. A later version rebuilds what it skipped, including historical curation.
- **Change notices.** When the catalog changes, it sends a short notice on the CortexKit message bus, so other modules refresh at once instead of on their next check.
- **Platforms.** It works the same on macOS, Linux and Windows. CortexKit chooses where its data is stored on each system.

## Security

- **Network.** It connects only to `https://models.cortexkit.io`. It sends no data about you or your usage, only requests for catalog releases. If your company or antivirus inspects HTTPS, the download can use a certificate trusted by your computer. That certificate does not change who can sign the catalog. The download uses the proxy from your macOS or Windows network settings, or the one in the setting `proxy` of the CortexKit service. Scripts that choose a proxy (PAC) and automatic detection aren't supported; enter the address in that setting instead.
- **Integrity.** A release that fails its signature, hash or order check is refused, and the last good catalog keeps serving. A refused release shows in `ck models status` and in health.
- **Credentials.** It holds no API keys, sign-ins or other secrets. It never sends a model request.
- **Endpoint addresses.** The catalog states each provider's endpoint, but Model Catalog never sends anything there. Model Runner and Third-Party Harnesses send your provider keys only to the hosts the Credential Vault allows for each key, so a wrong address in the catalog cannot send a key elsewhere.
- **Storage.** It keeps one SQLite database in its data folder, with the catalog history, the signed releases it applied, and your own grades and marks. Backup and Restore includes this database.
- **Approvals.** It asks for none. The commands that change your own records preview by default and need `--commit`.
- **Access.** CortexKit decides which modules may call it. Automations can only read models.
- **Known limits.** Prices and limits are what providers publish. A missing value means unknown, never free or unlimited. A provider can change a price before the catalog does; the change then reaches the catalog when the online catalog is next updated.

## Settings

Model Catalog has no user settings. It always reads the official signed catalog
and ignores the old `source` entry in `fusiform.jsonc` if an earlier setup left
one behind.

## Commands

Run `ck models --help` for the command list and `ck models <verb> --help`
for the options for that command. `-h` also works, and help works without
the CortexKit service.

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

`ck doctor` can check Model Catalog's files while the CortexKit service is stopped. It
reports a missing database, a schema that needs a newer Model Catalog build,
a missing or unreadable backup descriptor,
and a models.dev database that was moved aside. It also reports when no
signed release has been applied yet or the last applied release is more than
24 hours old, and when this computer's clock is more than an hour behind the
newest signed release. The age is not the time of the last successful online check;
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
- **"the price history is still loading".** This is normal in the first minutes on a new computer. Current models and prices already work. If it stays for longer, the same line names the reason.
- **"the catalog is being brought up to date after an update of the program".** This can take a few minutes after an update, and nothing is wrong: the status stays **ok**, and models and prices stay available. If it fails or stops, the status becomes **degraded** and the same line names the reason.
- **"the published store poll loop has had no activity".** Restart the module.
- **"this computer's clock is about … behind the newest signed release".** Set the clock. Until then, models and prices are served as of that release, and a price that starts later starts too late. The status stays **ok** if nothing else is wrong.
- **The message bus has been unreachable for a minute.** Other modules then refresh on their own schedule instead of at once.
- **The backup descriptor could not be written.** Backups may miss the catalog database until this is fixed.
- **"store quick_check returned: …".** The background database check found a problem. Model Catalog starts serving before the check and keeps serving if it fails. Restore the database from a backup if the damage is confirmed.

It reports **failing** only when its database could not be opened, and then it answers no reads. If the disk is full, make room: Model Catalog tries again at least once a minute and needs no restart. The same line says whether it is trying again. If it isn't, repair what the line names and restart the module.

If a model you expect is missing, check `ck models get --provider <id> --include-retired`. A model shown as `absent` was withdrawn by its provider.
