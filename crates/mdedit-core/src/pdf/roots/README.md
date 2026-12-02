# Timestamp service roots

The roots mdedit recognises timestamp services by (see `../trust.rs`). They
cover the widely used free services: DigiCert (`timestamp.digicert.com`),
Sectigo and Entrust (`timestamp.sectigo.com`, `timestamp.entrust.net`),
GlobalSign (`timestamp.globalsign.com`) and SSL.com (`ts.ssl.com`). A service
not on this list can still be recognised by trusting its certificate, or its
issuer's, in mdedit's settings.

They are recognised for timestamps only: no signer is trusted because of
them.

Taken from Mozilla's root store as Arch Linux ships it
(`ca-certificates-mozilla` 3.134-1, via `trust extract`), on 2026-12-02.

| File | Certificate | SHA-256 |
|---|---|---|
| `digicert-trusted-root-g4.der` | DigiCert Trusted Root G4 | `552f7bdcf1a7af9e6ce672017f4f12abf77240c78e761ac203d1d9d20ac89988` |
| `digicert-assured-id-root.der` | DigiCert Assured ID Root CA | `3e9099b5015e8f486c00bcea9d111ee721faba355a89bcf1df69561e3dc6325c` |
| `usertrust-rsa.der` | USERTrust RSA Certification Authority (Sectigo) | `e793c9b02fd8aa13e21c31228accb08119643b749c898964b1746d46c3d4cbd2` |
| `globalsign-root-r6.der` | GlobalSign Root CA - R6 | `2cabeafe37d06ca22aba7391c0033d25982952c453647349763a3ab5ad6ccf69` |
| `sslcom-root-rsa.der` | SSL.com Root Certification Authority RSA | `85666a562ee0be5ce925c1d8890a6f76a87ec16d4d7d5f29ea7419cf20123b69` |
