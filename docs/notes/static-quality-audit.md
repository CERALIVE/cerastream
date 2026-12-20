# Static-quality deepening audit

Date: 2026-08-28. Scope: bounded Clippy selection, production
`unwrap`/`expect` audit, compiler dead-code warnings, and unused Cargo dependencies.
The architecture findings F1–F9 in [`quality-findings.md`](quality-findings.md)
remain open and were not implementation scope for this pass.

## Full discovery candidate list (enumerated before selection)

Discovery command:

```bash
cargo clippy --workspace --all-targets -- \
  -W clippy::pedantic -W clippy::nursery
```

The warn-only run completed and exposed these 62 distinct lint names before the
accepted set was chosen:

```text
assigning_clones borrow_as_ptr cast_lossless cast_possible_truncation
cast_possible_wrap cast_precision_loss cast_sign_loss decimal_bitwise_operands
derive_partial_eq_without_eq doc_link_code doc_markdown duration_suboptimal_units
elidable_lifetime_names equatable_if_let float_cmp format_push_string
future_not_send ignore_without_reason ignored_unit_patterns items_after_statements
iter_on_single_items manual_assert manual_let_else map_unwrap_or match_same_arms
match_wildcard_for_single_variants missing_const_for_fn missing_errors_doc
missing_panics_doc must_use_candidate needless_collect needless_continue
needless_pass_by_value no_effect_underscore_binding nonminimal_bool option_if_let_else
option_option or_fun_call redundant_clone redundant_closure_for_method_calls
redundant_pub_crate semicolon_if_nothing_returned significant_drop_in_scrutinee
significant_drop_tightening similar_names single_match_else struct_field_names
suboptimal_flops suspicious_operation_groupings too_long_first_doc_paragraph
trivially_copy_pass_by_ref unchecked_time_subtraction uninhabited_references
uninlined_format_args unnecessary_debug_formatting unnecessary_trailing_comma
unnecessary_wraps unnested_or_patterns unused_self use_self useless_let_if_seq
wildcard_imports
```

## Accepted bounded set

Exactly six lints were enabled in one pass; this list is closed for this todo:

| Lint | Why enabled |
|---|---|
| `suspicious_operation_groupings` | Flags boolean/arithmetic groupings that resemble operand mix-ups; the bitrate parity expression received a narrow reasoned allow. |
| `unchecked_time_subtraction` | Prevents test and production deadline arithmetic from panicking when a duration underflows. |
| `significant_drop_in_scrutinee` | Makes lock-guard lifetimes explicit so `if let` scrutinees cannot retain mutex guards across branch bodies. |
| `redundant_clone` | Removes unnecessary ownership traffic, including clones on graph/session paths. |
| `needless_collect` | Avoids temporary allocations unless collection is required for concurrency; the start-race barrier has a reasoned allow. |
| `nonminimal_bool` | Keeps boolean safety assertions directly reviewable. |

Every warning produced by those six lints was fixed except two explicit,
reason-bearing allows: the adaptive controller intentionally compares one timestamp
against two independent deadlines, and the concurrent-start test must spawn every
worker before joining any worker.

## Candidates deliberately left off

The remaining lints stay **off** for this bounded pass:

- **Numeric/parity churn:** `cast_lossless`, `cast_possible_truncation`,
  `cast_possible_wrap`, `cast_precision_loss`, `cast_sign_loss`, `float_cmp`,
  `suboptimal_flops`, `decimal_bitwise_operands` — the bitrate controller is an
  operation-for-operation C parity port, and numeric changes require a dedicated
  parity review rather than lint-driven rewriting.
- **Documentation volume:** `doc_link_code`, `doc_markdown`, `missing_errors_doc`,
  `missing_panics_doc`, `too_long_first_doc_paragraph` — hundreds of prose-only
  findings would swamp the behavioral signal and belong in the docs-truth todo.
- **Public/API reshaping:** `derive_partial_eq_without_eq`, `must_use_candidate`,
  `needless_pass_by_value`, `option_option`, `struct_field_names`,
  `trivially_copy_pass_by_ref`, `uninhabited_references`, `unnecessary_wraps` — these
  can change published or trait-facing shapes and need consumer-specific review.
- **Large mechanical refactors:** `assigning_clones`, `format_push_string`,
  `missing_const_for_fn`, `redundant_pub_crate`, `use_self`, `unused_self` — their
  warning counts are broad and mostly cosmetic, violating the one-pass bound.
- **Style-only rewrites:** `elidable_lifetime_names`, `equatable_if_let`,
  `ignored_unit_patterns`, `items_after_statements`, `iter_on_single_items`,
  `manual_assert`, `manual_let_else`, `map_unwrap_or`, `match_same_arms`,
  `match_wildcard_for_single_variants`, `needless_continue`, `option_if_let_else`,
  `or_fun_call`, `redundant_closure_for_method_calls`,
  `semicolon_if_nothing_returned`, `similar_names`, `single_match_else`,
  `uninlined_format_args`, `unnecessary_debug_formatting`,
  `unnecessary_trailing_comma`, `unnested_or_patterns`, `useless_let_if_seq`,
  `wildcard_imports` — no correctness benefit justified their review churn here.
- **Separate policy/finding ownership:** `borrow_as_ptr`, `future_not_send`,
  `ignore_without_reason`, `no_effect_underscore_binding`,
  `significant_drop_tightening` — each needs its own FFI, async-dispatch, ignored-test,
  or lock-scope policy; notably `future_not_send` intersects open finding F5 and was
  not used to pull todo 8 into this pass.

## Panic-shortcut audit

The baseline contained 6 production `.unwrap()` calls and 22 production
`.expect()` calls. All 6 unwraps and 8 expects were converted to explicit error
handling, typed `io::Error`, exhaustive matching, or non-panicking option handling.
The 14 retained expects state their invariant at the call site: seven Cargo-build
fail-fast checks, three poisoned RTMP mutex checks, two exclusive-map snapshot
checks, one exhaustive balancer-enum check, and one transcode-session encoder check.
The Cargo build script also carries a reasoned `clippy::expect_used` allow because
its only valid failure behavior is to abort the build with dependency context.

[`../../scripts/check_unwrap_audit.sh`](../../scripts/check_unwrap_audit.sh) delegates
to the repository's tested Rust lexer, excluding test-only regions, files that only a
`#[cfg(test)]` module declares, test directories, comments, strings, and generated files.
CI runs it on every code change. A scratch production `.unwrap()` made it fail;
the same gate passes after that scratch line is removed.

## Dead-code and dependency sweep

- `cargo +stable build --workspace`: clean, with no compiler warnings.
- `cargo machete`: no unused dependencies.
- The sweep found one newly exposed dead helper, `alsa_card_key`: the caller already
  held the parsed `AlsaPcmSpec::Card::card_id`, so reparsing the same string was
  redundant. The helper and its helper-only test were removed; behavior is unchanged.
