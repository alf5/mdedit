# EU list of trusted lists: signing certificates

The certificates the European Commission signs the EU list of trusted lists
(`https://ec.europa.eu/tools/lotl/eu-lotl.xml`) with, which mdedit starts
from (see `../eu_list.rs`). A list is believed only when one of these signed
it, or a certificate a list they signed names for the job (the EU's "pivot"
lists, which hand over to new certificates as old ones expire).

Taken on 2026-12-03 from the list itself, sequence 399, fetched over https
from `ec.europa.eu`: the certificates its own entry (territory `EU`) names.
The list's legal notice points to the Official Journal notice that announces
them, C/2026/1944 (`https://eur-lex.europa.eu/eli/C/2026/1944/oj`); EUR-Lex
refuses automated downloads, so they were not compared with it here.

| File | Certificate | Valid until | SHA-256 |
|---|---|---|---|
| `lotl-signer-1.der` | Patrick Kremer (Signature) | 2028-05-30 | `d2064fdd70f6982dcc516b86d9d5c56aea939417c624b2e478c0b29de54f8474` |
| `lotl-signer-2.der` | EUROPEAN COMMISSION | 2027-11-17 | `e0a620fbb6747362bb933ac44169d676a553444716cf5f31605f12a22b8396b1` |
| `lotl-signer-3.der` | IOANNA KALOGEROPOULOU | 2029-11-23 | `c0641c4f7d56c431b1c924742db7fce9c1eef7d7fd212113a2768486b3abcdc5` |
| `lotl-signer-4.der` | VICENTE ANDREU NAVARRO | 2027-05-06 | `df7e29360c34b2b8d6d5f40325c1d4d12c9922cecd33b7407674a74b2b3ca1e5` |
| `lotl-signer-5.der` | APOSTOLOS APLADAS | 2027-04-26 | `b63d416744e7098bf9ec2caa596a93bc2468e37f8284ba65ecc061711bcbaa18` |
| `lotl-signer-6.der` | EUROPEAN COMMISSION | 2029-12-17 | `236103f03a8031ae8f47f9059bf8de38564cdbfebedde4a597d50f8980aa653b` |
