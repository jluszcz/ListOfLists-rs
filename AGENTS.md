# AGENTS.md

This file provides guidance to AI coding agents when working with code in this repository.

## Commands

- `cargo clippy --all-targets -- -D warnings` - lint as CI does
- `pre-commit run --all-files` - the commit gate
- `scripts/render-fixtures.sh rendered` - render `index.template` against every fixture with minification on. To
  validate locally, run the `vnu-jar` commands from `.github/workflows/validate-template.yml` against
  `rendered` (needs Java).

CI runs on `ubuntu-24.04-arm` against `aarch64-unknown-linux-musl` via the shared `jluszcz/github-utils`
workflows; on a push to `main` it also deploys the Lambda. Terraform is never *applied* by CI.

`terraform validate` runs against `shared/` only: `site-module/` declares `configuration_aliases` and cannot be
validated without a caller, and every caller lives under the gitignored `/sites/`.

Template validation gates both the template's S3 upload and the Lambda deploy, so invalid rendered output never
ships. `vnu-jar` is pinned in `.github/vnu/package.json` rather than inline in the workflow because Dependabot only
bumps versions it finds in a manifest. The fixtures and render script are absent from `ci.yml`'s `on.push.paths` for
the same reason as Terraform below; the PR trigger still runs the check on every PR.

The Terraform check is deliberately absent from `on.push.paths`. That filter gates the *whole* workflow, and `package`/`deploy` are gated only by `if: github.event_name == 'push'` — listing `.tf` there would make a Terraform-only push to `main` deploy the Lambda. The `pull_request` trigger has no path filter, so the check still runs on every PR, which is where it gates.

## Dependency Versioning

Pin 0.x dependencies to their **minor** version (`futures = "0.3"`, not `futures = "0"`). For 0.x crates the minor
version is the breaking axis, so a bare `"0"` resolves to `<1.0.0` and lets breaking releases through silently.

## The template ships separately

`index.template` is its own S3 object, not compiled into the binary, so nothing in the build parses it — yet a
template that fails to render breaks *every* site the generator produces. The `cargo test` render tests are the
only guard in front of that, which is why `index.template` is in CI's push paths.
`tests/fixtures/example.com.json` is shaped like the production sites (footer imports and links, visible lists
behind a hidden one, escaping-sensitive text); keep it in step with the data model.

Common footer icons are inlined because an icon kit costs visitors hundreds of KB to draw one or two glyphs. Prefer
adding an icon to the template's `inline_icons` over a `footer.imports` entry, copying the path from
[Font Awesome Free](https://fontawesome.com/search?ic=free) at the version the template's credit names. The keys are Font
Awesome class names, so a site's JSON works the same whether an icon is inlined or drawn by an imported kit.

The icons are CC BY 4.0, so the served page has to carry the credit. It must stay a `<metadata>` element inside each SVG:
`minify-html` strips every HTML comment, `<!--!` included.

## Terraform

`shared/`, `site-module/` and each `sites/<site_url>/` are independent root modules (the module has none of its
own). **`sites/` is gitignored** so individual site identities never enter the repo; scaffold one with
`scripts/new-site.sh`. Each site grants the shared `list-of-lists.lambda` role `cloudfront:CreateInvalidation` on its own
distribution, because `shared/` can't name the distributions; a new site's pages stay stale after a render until it is applied.

The favicon filename in the template is shared by every site and served `immutable`, so changing an icon means a new
filename, not new content under the old one. A version query is no substitute: CloudFront leaves it out of the cache key,
so the edge would answer with the old icon and browsers would keep it for a year. Merging ships the template, so
`terraform apply` the new file for every site *before* merging the rename.

Each directory carries a gitignored direnv `.envrc`: `cd` into it and run `terraform` there — no
`-backend-config` or workspace switching. On a new machine, `direnv allow` once per directory.

The function, its execution role and log group, its errors alarm and the GitHub deploy role come from the
[`lambda-utils`](https://github.com/jluszcz/lambda-utils) Terraform module; only this function's own policies and
triggers are declared in `shared/`. The deploy role trusts `refs/heads/main` only, so a workflow on any other branch cannot
assume it; the same holds for the `list-of-lists.github-update` role and each site's `<site_name>.github-update` role. The alarm mails the account's `alarms` SNS topic, which lives in the AmazonWebServices repo.
