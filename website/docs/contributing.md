---
title: Contributing
---

# Contributing

See the repository's
[contribution guide](https://github.com/hxyulin/hadris/blob/main/CONTRIBUTING.md)
for the Rust toolchain, feature checks, semver checks, specification annotations,
and pull-request workflow.

For documentation changes:

```bash
python3 scripts/check-docs.py
cd website
npm ci
npm start
```

Run `npm run build` before submitting a pull request.

The site is versioned. `website/docs` holds the unreleased docs, served
at the site root, built from `main`; `next/` redirects preserve earlier links.
The default version label comes from the umbrella manifest, not
a Git branch. The docs of each released minor are generated from its
newest release tag (`vX.Y.Z` for 2.x, the umbrella crate's
`hadris-vX.Y.Z` from 3.0) and are not committed. Released snapshots are served under their minor
version, such as `2.5/`. To build the site with every version, from a clone with full
history and tags:

```bash
cd website
npm run versions
npm run build
```

`npm run versions` rewrites `versions.json`, `versioned_docs/` and
`versioned_sidebars/`; delete them to go back to a build of the current
docs only. A release rebuilds the deployed site, so a new minor appears
without further changes.

When Cargo features change, update the [feature matrix](./concepts/features.md)
and affected crate README in the same pull request.
