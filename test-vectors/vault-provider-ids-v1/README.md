# Vault provider ids

`fusiform-provider-ids.txt` is a copy of `docs/fusiform-provider-ids.txt` from
the credential vault's repository ([cortexkit/claustrum](https://github.com/cortexkit/claustrum)).
It lists every provider id the vault's rows name, one per line, sorted. The
vault keeps its own copy current with a test.

Copied from claustrum commit `7e9e19064cda76fa8ef4dce0ed9a24f8ca20102c`,
SHA-256 `567b1b16a01b6b37251c81a9877d5a69f7e66a817603962fdeecf79cd881ad4f`.

`providers_vector::every_provider_the_vault_names_stays_in_the_vector` fails
when the rendered provider vector lacks any id in this list, so a models.dev
seed refresh cannot silently drop a provider the vault uses. When the vault
adds or retires rows, copy the new file and update the commit and checksum
above.
