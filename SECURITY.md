# Security

## Reporting a vulnerability

On this repository's page, open the "Security" tab and choose "Report a
vulnerability". Only the maintainers see the report. Please don't open a
public issue for it.

Include what you found, how to reproduce it, and what you think the impact is.

## Threat model

Fusiform runs on your computer as a module under the CortexKit supervisor. This
section states what it trusts, what it treats as untrusted input, and what it
never does.

### Untrusted until verified: the online catalog

Fusiform reads `https://models.cortexkit.io` over HTTPS. Nothing from it is
stored or served before these checks pass:

- Every release carries an Ed25519 signature. The key is built into the program,
  and no setting changes the key or the address.
- A release names the one before it, and gives the hash of the whole catalog that
  results from it. A release that is out of order, changed, or leads to another
  catalog is refused, and the last good catalog keeps serving.
- Entries that this version doesn't understand are skipped whole and reported,
  never served in part.

A signature shows who published a value, not that the value is right. Most facts
come from the public [models.dev](https://models.dev) catalog, and the rest is
written by hand with its source. A wrong price or limit there is served until it
is corrected there.

**Endpoint addresses** are part of the catalog. Fusiform never sends anything to
them. The programs that send provider keys must compare the address with the
hosts that the key's owner allowed, and not rely on the catalog for it.

### Trusted: the supervisor, callers and the store

- **The supervisor (subc)** authenticates the module's connection, tells it where
  its data lives, and routes calls to it.
- **Callers.** Fusiform does no authorization of its own. Any program that the
  supervisor routes to it can use all of its tools, including those that write:
  your own grades and routing marks, and notes that the record was wrong over a
  past period. They change nothing without an explicit commit, name one model or
  one record each, and never delete history. Automations are the exception: they
  can only read models.
- **The store** is a SQLite file in the module's data folder. Anyone who can write
  that file can change what fusiform serves.

### What fusiform never does

- It holds no API keys, sign-ins or other secrets.
- It sends nothing about you or your usage. Its only connection to the internet is
  the one to `https://models.cortexkit.io`, which sees your IP address and the
  program's name and version. The other connections are local, to the supervisor
  and to CortexKit's message bus.
- It sends no model requests, and it runs nothing that it downloads.
