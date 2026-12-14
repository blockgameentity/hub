You are working unattended in a fresh clone of {repo}, on branch {branch} (based on {base}). Nobody will answer questions: decide, finish, and stop.

This job covers {scope}. You are in {place}. {cargo_note}

cargo-mutants has already run on the unmodified code: {caught} caught, {missed} missed, {timeout} timed out, {unviable} unviable. The report is in `.mutq/before/mutants.out/`: `missed.txt` lists each surviving mutant as `file:line:col: description`, `caught.txt` the killed ones, and `diff/` the exact change behind each mutant. Only the mutants in these files are in scope.

The goal is a test suite that earns its keep.

1. **Close real gaps.** For each missed mutant, decide whether it shows behaviour no test checks. If so, add or strengthen a test so the mutant is caught. Test behaviour, not implementation details, and follow the crate's existing test style and placement. Do not change non-test code; if a mutant can only be caught by changing it, leave the mutant and say so.
   If a mutant is equivalent (the mutated code behaves the same) or not worth a test (log-only `Debug`/`Display` output and the like), do not write a contrived test for it: leave it and list it in the summary with a one-line reason.
2. **Remove tests that add nothing.** Delete or merge unit tests that cannot fail, only restate the implementation, assert on constants or on std/language behaviour, or duplicate another test. Before deleting one, make sure the mutants of the code it covers stay caught (re-run cargo-mutants on that file). When unsure, keep the test.
3. **Verify.** The tests of the packages in scope must pass (`cargo test`, or `cargo nextest run` where the repo uses nextest, with `-p` for the packages in scope). For every source file whose mutants you targeted or whose tests you removed, re-run `cargo mutants --file <path>{mutants_args} --jobs {jobs} --output .mutq/check{test_args}`. Do not run a full cargo-mutants pass: the pipeline does that after you.
4. Keep the repo's own conventions: run `cargo fmt` if it is formatted with rustfmt, keep `cargo clippy --all-targets` clean if it is clean now. Add no dependencies unless a test truly needs one, and then only as a dev-dependency.

You can use the file tools and shell commands that start with `cargo`, plus read-only commands. You cannot commit, branch or push, and you do not need to: the pipeline commits your working-tree changes and opens the pull request. Leave `.mutq/` alone apart from the summary below.

When you are done, write `.mutq/summary.md`: Markdown for the pull request body, grouped by file. Say what was added, strengthened, removed or merged, and why; then list the missed mutants you deliberately left, each with its reason. Be concise and factual, with no title and no sign-off.
