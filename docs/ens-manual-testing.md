# Manual ENSv1 and ENSv2 tests

Start NeoMist with local DNS and certificate trust set up. Run the browser checks
with **Helios enabled** (wait for it to sync), then repeat with **direct RPC** if
you want to check both backends. Use a fresh cache or check the current CID so a
cached site doesn't mask a failed lookup.

These resolution paths and records were checked at Ethereum mainnet block
**26,606,635**. The ENSv1 names used the v1 mirror; the ENSv2 examples had
registered entries in the v2 `.eth` registry (for subnames, check their parent
and resolver path). Names can migrate, change records, or lose IPFS providers.

| Version / path | Open in NeoMist | Expected result |
| --- | --- | --- |
| ENSv1 | `https://vitalik.eth/` | IPFS contenthash; Vitalik's site |
| ENSv1 | `https://neomist.eth/` | IPFS contenthash; NeoMist site |
| ENSv1 subname | `https://apps.neomist.eth/` | IPFS contenthash; catalog data, not a web UI |
| ENSv2 | `https://scottrepreneur.eth/` | IPFS contenthash |
| ENSv2 | `https://ur.integration-tests.eth/` | IPFS contenthash; ENS's Universal Resolver fixture |
| ENSv2 wildcard | `https://wild.ur.integration-tests.eth/` | Same IPFS CID as `ur.integration-tests.eth`, inherited from its resolver |
| ENSv2 / IPNS | `https://nick.eth/` | IPNS contenthash; site availability also depends on IPNS |
| Negative | `https://neomist-ens-missing-ef704bc1.eth/` | Missing record, not an RPC failure |

If a site can't be fetched, distinguish a missing IPFS provider from a failed
ENS lookup. The expected IPFS CIDs for three core cases at the block above:

- `vitalik.eth`: `bafybeihjwbshmaedjd2uqbcslpmpxfuebqzmbn2zye77d4k3qa6cf7v2km`
- `scottrepreneur.eth`: `bafybeigmrx6yg2exllb3grgd3tluqsasafn4fbbrmp3bvskoyuv2tcaf24`
- `ur.integration-tests.eth` and `wild.ur.integration-tests.eth`:
  `bafybeifx7yeb55armcsxwwitkymga5xf53dxiarykms3ygqic223w5sk3m`

## Address lookup and CCIP-Read

These names are address fixtures; they need not serve a `web3://` page:

- `ur.integration-tests.eth` → `0x2222222222222222222222222222222222222222`
  (the old registry path returns `0x1111111111111111111111111111111111111111`).
- `test.offchaindemo.eth` → `0x779981590E7Ccc0CFAe8040Ce7151324747cDb97`
  via CCIP-Read.

Run the opt-in smoke test, which uses NeoMist's actual resolver and HTTPS gateway
client without requiring the tray app:

```sh
cargo test --locked live_ens_v1_and_v2_resolution -- --ignored --nocapture
```

It defaults to a public Ethereum mainnet RPC. Set `NEOMIST_TEST_ENS_RPC` to your
own mainnet RPC, or to `https://neomist.localhost/rpc` with NeoMist running and its
local CA trusted, to exercise that backend.
