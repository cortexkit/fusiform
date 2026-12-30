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
```

To use that model again, take back your own mark:

```
ck models decommission openai/gpt-6.1-sol --withdraw --reason "needed again"
```

The catalog can take a model out of routing too, for everybody. To use such a model all the same on this computer:

```
ck models restore openai/gpt-6.1-sol --reason "I still need it"
```

Don't use `restore` to undo your own `decommission`. It would stay in force, and if the catalog takes the model out later, this computer would go on using it. If you did that, the command with `--withdraw` above takes it back too.

Some models have a published grade of their own for some reasoning efforts, such as `high`. Your grade doesn't change those. After `ck models grade`, a line names these efforts. To change one, name it:

```
ck models grade openai/gpt-6.2-sol --effort-grade high --elo 2000 --eq 1700 --reason "my own ranking"
```

Your own grades and marks apply only on this computer. Replies label them as yours, and they are never sent to the online catalog.

## Features

- **Signed online catalog.** Model Catalog reads `https://models.cortexkit.io`, checks every release against the catalog's built-in signing key, and applies only releases that pass. New published models and prices arrive within about ten minutes when everything is working. If a check fails or the catalog isn't complete, Model Catalog checks every minute.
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
catalog, stop Model Catalog, move `store.db` aside together with `store.db-wal`,
`store.db-shm` and `store.db-journal` if they are there, then start Model Catalog
again. The rebuilt database will not contain your local `ck models grade` and
`ck models decommission` overrides. To get those back from a backup, see
[Put a backup back](#put-a-backup-back).

## Put a backup back

You rarely need this. The catalog itself comes from the internet, so a new computer gets all models and prices without a backup. Only what you made yourself is missing there: your own grades, your marks and your corrections. Put a backup back if you want those, or if the database is damaged.

Backup and Restore puts the restored file into a folder that you choose. It doesn't replace the database in use. You do that yourself, and it works the same on macOS, Linux and Windows:

1. Open Backup & Restore in Alfonso Desktop, choose a restore point, and select **Restore…** beside the database of Model Catalog (`fusiform/store`). Choose an empty folder. Inside it you then find a folder `fusiform_store` with the file `store.db`.
2. Stop Model Catalog. Type `ck module stop fusiform`, then `ck module list`. The line for `fusiform` has to say `stopped`.
3. Open the data folder of Model Catalog:
   - macOS and Linux: `~/.local/share/cortexkit/fusiform`, or `$XDG_DATA_HOME/cortexkit/fusiform` if you set `XDG_DATA_HOME`. The folder `.local` is hidden. In the Finder, choose **Go > Go to Folder…** and type the path.
   - Windows: `%LOCALAPPDATA%\cortexkit\fusiform`. Type it into the address bar of the Explorer.
4. Move `store.db` to another place, for example a new folder on your desktop. Move `store.db-wal`, `store.db-shm` and `store.db-journal` there too, all that you find. Leave the other files.
5. Copy the restored `store.db` into the data folder.
6. Start Model Catalog. Type `ck module start fusiform`.

**Don't skip the files beside `store.db`.** They belong to the old database. An old `store.db-wal` mixes the old data into the restored data, and the result can be wrong without any warning. An old `store.db-journal` can empty the restored file.

To check, type `ck models grades` and `ck models marks`. Your own entries say `user`. `ck models status` shows how the newer catalog updates arrive, which takes a few minutes. Grades, marks and corrections that you made after the backup are not in it. If something went wrong, stop Model Catalog again and move the old files back, all together.

## Troubleshooting

`ck health fusiform` shows how Model Catalog is doing. If something is wrong, it says in one or two sentences what that means for you and what to do. The desktop app shows the same sentences. If several things are wrong, you see the one to look at first. The technical reason, for a problem report for example, is in `ck health fusiform --verbose`.

**Failing** means that Model Catalog offers no models at the moment:

- **"The disk is full, so Model Catalog can't start and offers no models. Please make some room. It then starts by itself within a minute."** You don't need to restart anything.
- **"Model Catalog can't open its data and offers no models. It keeps trying by itself. If this lasts, please check that the disk has free space, or restart the computer."**
- **"Model Catalog is older than the data on this computer, so it can't start and offers no models. To install the newest version, run `ck upgrade`"**
- **"Model Catalog can't open its data and offers no models. Please check that your account may open and change its files. Then run `ck module restart fusiform`"** Where the files are stands under [Put a backup back](#put-a-backup-back).
- **"Model Catalog's data is damaged. Stop it, move its store.db files to another folder and start it again. Only your own grades, marks and corrections then have to come from a backup."** Models and prices come back by themselves from the internet. If you made grades, marks or corrections of your own, [put a backup back](#put-a-backup-back) instead, which tells you where the files are. Keep the old files until everything works.
- **"Model Catalog is starting. Its models are there in a moment."**

**Degraded** means that something needs a look. Most of the time, the models that you have stay available:

- **"The disk is too full for new models and prices. Please make some room. Model Catalog then goes on by itself."**
- **"Model Catalog can't connect because the date or time of this computer may be wrong. Please set the clock. It then connects by itself."**
- **"Model Catalog can't connect securely. If this network has a sign-in page, please open it in your browser. On a company network, your IT department can help."** Hotels, trains and cafés often have such a page. A company can inspect connections; its own certificate then has to be installed on this computer.
- **"Model Catalog can't get through this network's proxy. Please check the proxy address in the settings of CortexKit. On a company network, your IT department can help."** See [Security](#security) for where the address comes from.
- **"Model Catalog can't reach its server. Please check your internet connection. If other websites work, just wait: it keeps trying by itself."**
- **"Model Catalog gets no usable answer from its server. If this network has a sign-in page, please open it in your browser. Otherwise just wait: it keeps trying by itself."**
- **"This catalog was withdrawn for safety, so no models are offered. A corrected one is loaded by itself once it is there."**
- **"The Credential Vault is locked, so Model Catalog can't check its catalog and offers no models. Please sign in at this computer or unlock the vault. The models then come back by themselves."** This happens after the computer restarted and nobody has signed in yet, for example if you connect over SSH.
- **"Model Catalog is waiting for the Credential Vault. The models are there as soon as it answers. If this lasts, run `ck module restart claustrum`"** This can happen when Model Catalog starts while the vault is restarting.
- **"Model Catalog's data may be damaged. …"** The rest is the same as under failing. A check of the database found a fault. Model Catalog goes on serving until you do something.
- **"Model Catalog has stopped looking for new models and prices. The ones you have stay available. To start it again, run `ck module restart fusiform`"**
- **"An update of the catalog takes longer than usual. Your models stay available. If this lasts for more than 15 minutes, run `ck module restart fusiform`"**
- **"Model Catalog can't save one of its files. Please check that your account may change the files in its data folder. It keeps trying by itself."**
- **"Your own grades, marks and corrections aren't backed up at the moment. Please check that the disk has free space. Then run `ck module restart fusiform`"**
- **"Model Catalog found a fault in its data and loaded the catalog again. Please check that your own grades are complete: run `ck models grades`"** This stays until the next restart.
- **"Model Catalog is checking and loading its catalog. Until that is done, no models are offered. If this lasts for more than 15 minutes, run `ck module restart fusiform`"**
- **"Model Catalog couldn't use the newest update of the catalog. It keeps trying by itself. If this lasts for more than a day, run `ck upgrade`"**
- **"Model Catalog is loading its first catalog. The models are usually there within a minute."** This is normal on a new computer.
- **"Model Catalog is looking for new models and prices. The ones you have stay available, and you don't need to do anything."** This is normal for up to a minute after a start, or after the computer slept.
- **"News about models and prices can reach other parts of CortexKit a little later at the moment. You don't need to do anything."**

**Ok** usually has no sentence. There are two exceptions:

- **"The clock of this computer is behind, so new prices can start too late here. Please set the clock."**
- **"The current models and prices are here, but the price history hasn't arrived yet. Model Catalog keeps trying by itself."** On a new computer, the history is a separate, larger download, and it failed. You don't need to do anything, and the sentence goes away once the history is there. The reason is in `ck health fusiform --verbose`. If the disk is full, or the current models and prices can't be checked either, health is degraded and says so.

Two things that take a few minutes are no problem, so only `--verbose` shows them: a new computer still loads its price history, and an update of the program brings the catalog up to date. Models and prices are there meanwhile.

On a new computer, programs that ask for models get "Model Catalog is downloading its first catalog; try again shortly" at first. After four failed tries they get "Model Catalog can't download its first catalog. Run `ck models status` to see why." The same goes for the price history.

`ck module logs fusiform` says when checks for new releases begin to fail, why, and when they work again.

### Why isn't my new model offered?

Go through these reasons in this order. The examples use `openai`; type your own provider and model.

1. **The catalog doesn't have it yet.** Type `ck models get --provider openai --include-retired`. You see one line for each model. If yours isn't there, wait: new models arrive within about ten minutes of publication in the online catalog. If its line says `absent`, the provider has withdrawn it.
2. **Nobody has graded it yet.** Look at the same line. A graded chat model has `quality.elo=` and `quality.eq=` there. Without them, AI Model Routing doesn't choose the model by itself. This is normal for a new model, because grades are set by hand. You can wait, or give it a grade of your own:
   - Type `ck models get --model openai/gpt-6.2-sol`. If you see a line `model.canonical_id`, use its value, without the quotation marks, as the name in the next command. If not, use the provider and model as you typed them.
   - Type `ck models grade openai/gpt-6.2-sol --elo 2000 --eq 1700 --reason "my own ranking" --commit`.
3. **It was taken out of routing.** The line from step 1 then says `out of routing`. Type `ck models marks` to see who did it and why. If it says `user`, it was you: take it back with `ck models decommission <model> --withdraw --reason "needed again" --commit`. If it says `operator`, the catalog did it for everybody: to use the model all the same, type `ck models restore <model> --reason "I still need it" --commit`. For `<model>`, use the name at the start of the line in `ck models marks`.
4. **It isn't offered for your kind of sign-in.** Type `ck models get --model openai/gpt-6.2-sol` and look for `allowed login methods`. `apikey` is an API key, `chatgpt` a ChatGPT sign-in and `antigravity` a Google Antigravity sign-in. If yours isn't named, this model doesn't work with it. Some models have no such line. With an API key, that doesn't matter. But if other models of the same provider name your sign-in there and yours has no line, AI Model Routing doesn't use it with that sign-in either.

If none of this fits, the reason is in AI Model Routing. For example, it uses models that are billed per use only when you name them, unless you allow more in its settings.
