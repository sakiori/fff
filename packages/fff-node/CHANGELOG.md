# @sakiori/fff-node

## 1.2.0

### Patch Changes

- The package holds the `LICENSE` file, which it lacked.
- Programs that follow an index hear of three changes as they happened:

  - The git status is told after every commit. About one commit in a hundred left its files `staged_new` until the next change. The status now also follows a branch that another worktree moves, and commits in a repository without reflogs.
  - On macOS, on APFS and HFS+, a rename inside the index is one `renamed` event instead of now and then a `removed` and a `created` one.
  - On macOS, changes made before a path was watched are no longer told as new when a repository outside the tree is added.
