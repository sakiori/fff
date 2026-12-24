# fff-mcp

## 1.2.0

### Minor Changes

- The archives and the signature of a release have new addresses. An archive keeps its name, `fff-mcp-v<version>-<target>.tar.gz`, and is at `https://gitlab.com/sakiori-oss/fff/-/releases/v<version>/downloads/<file>`, without `binaries/`. `SHA256SUMS` holds the checksum of every archive and `SHA256SUMS.sigstore.json` its signature; no archive has a checksum file or a signature of its own any more, and the certificate of the signature names the branch `main` instead of the release's tag. mise finds the archives by their names, as before; a script that downloads one needs the new address. The README's _Verifying a download_ shows the check.

### Patch Changes

- Programs that follow an index hear of three changes as they happened:

  - The git status is told after every commit. About one commit in a hundred left its files `staged_new` until the next change. The status now also follows a branch that another worktree moves, and commits in a repository without reflogs.
  - On macOS, on APFS and HFS+, a rename inside the index is one `renamed` event instead of now and then a `removed` and a `created` one.
  - On macOS, changes made before a path was watched are no longer told as new when a repository outside the tree is added.
