---
"fff-mcp": minor
---

The archives and the signature of a release have new addresses. An archive keeps its name, `fff-mcp-v<version>-<target>.tar.gz`, and is at `https://gitlab.com/sakiori-oss/fff/-/releases/v<version>/downloads/<file>`, without `binaries/`. `SHA256SUMS` holds the checksum of every archive and `SHA256SUMS.sigstore.json` its signature; no archive has a checksum file or a signature of its own any more, and the certificate of the signature names the branch `main` instead of the release's tag. mise finds the archives by their names, as before; a script that downloads one needs the new address. The README's _Verifying a download_ shows the check.
