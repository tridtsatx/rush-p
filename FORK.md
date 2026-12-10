# rush-p

rush-p is a fork of [brush](https://github.com/reubeno/brush) by reuben olinsky, kept as the embedded
bash of Pled Harness on Windows. The history is upstream's; brush's MIT license and attribution stay
as they are (see `LICENSE`).

What differs from upstream:

- The published packages are `rush-p-parser`, `rush-p-core`, `rush-p-builtins` and
  `rush-p-winnow-args-adapter`, versioned `<upstream version>-pled.N`. Their library names stay
  `brush_parser`, `brush_core`, `brush_builtins` and `brush_winnow_args_adapter`, and the workspace
  keeps upstream's directory and dependency names (`brush-core = { package = "rush-p-core", ... }`),
  so upstream merges stay cheap.
- Fixes from open upstream pull requests by other authors that Pled needs, and Pled's own fixes
  and extension points. Pled-specific behaviour lives behind extension traits; changes inside the
  parser and expansion code follow upstream's style.

Nothing is sent upstream: no pull requests, no pushes.

## Merging upstream

```sh
git remote add upstream https://github.com/reubeno/brush   # once, if missing
git fetch upstream
git merge upstream/main
```

Keep the merge as a merge commit. On conflicts in `Cargo.toml` files keep the `rush-p-*` package
names, the `-pled.N` versions and the `package = "rush-p-*"` dependency keys; take everything else
from upstream.

Taking an open upstream pull request:

```sh
git fetch upstream pull/<N>/head:pr-<N>
git merge pr-<N>    # or cherry-pick its commits when it is far behind upstream/main
```
