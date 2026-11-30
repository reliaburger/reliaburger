# Plan: Positioning

The maintainer opened the [Positioning milestone](https://github.com/reliaburger/reliaburger/milestone/38)
on 29 November 2026. It's docs and website only, with no version number. It
runs straight after 0.3.5 and has one aim: a newcomer who lands on the site
can tell within a minute who Reliaburger is for, what it does today, how
finished each part is, and what it would take to rely on it. Every claim
they read can be checked.

The laptop session leads it. The Studio supplies gated evidence
(measurements, test runs, recorded agent runs) whenever a claim needs one.
This plan covers what we'll do, in what order, which decisions are the
maintainer's, and how each claim gets checked before it ships.

## The rule for every claim

The site's strength is that its claims can be checked, and this milestone
mostly adds and rewrites claims. So every change follows one rule: **a
claim ships only with its evidence beside it.** That evidence can be a link
to a qualification record, a test, a manual section or a measurement in
`docs/qualification/`. A number gets its unit, its date and the release it
was measured on. A claim that's qualified somewhere else on the site
carries the same qualification wherever it appears ([#2550](https://github.com/reliaburger/reliaburger/issues/2550)).

To keep that true after the milestone, each batch adds or tightens a test
in `tests/suite/website.rs` or `scripts/ci/`, and
[#2552](https://github.com/reliaburger/reliaburger/issues/2552) makes stale
pages fail the suite.

## Decisions the maintainer makes first

Four issues ask for the maintainer's own words or choices. They go first,
as drafts in a comment on each issue, so nothing waits on them later:

| Issue | What the maintainer decides | What the laptop drafts |
|---|---|---|
| [#1344](https://github.com/reliaburger/reliaburger/issues/1344) | The main persona. The working assumption is a small team with a coding agent and no platform engineer | Two or three persona sketches, each with what it means for the homepage, the install tab and the docs |
| [#2549](https://github.com/reliaburger/reliaburger/issues/2549) | The homepage's first-screen copy, in their voice | A draft first screen for the chosen persona, with the jargon moved below the fold |
| [#2554](https://github.com/reliaburger/reliaburger/issues/2554) | The criteria for 1.0.0 (no date, per the 6 November decision) | A draft list, with where each criterion stands today and its issues |
| [#2555](https://github.com/reliaburger/reliaburger/issues/2555) | Whether to add a chat (Discord, Matrix or none) | The links and the two seed posts, ready to post |

[#2548](https://github.com/reliaburger/reliaburger/issues/2548)'s "what it
would take" list, posted on 30 November, also has seven questions marked
"Your call". They decide several rows of the full review, so they belong in
this first round too.

## Batches

Each batch is one branch, `positioning/<slug>`, from `main` after 0.3.5,
integrated as for 0.3.5: branches with no PRs, then one integration PR per
wave. Tests come first in every batch.

### Wave 1: the facts (no maintainer copy needed)

1. **The full features review**
   ([#2548](https://github.com/reliaburger/reliaburger/issues/2548)).
   Walk every row against v0.3.5.
   - Move the rows the list found ready: run a command in an instance and
     cron to Ready; proposals, agent tokens in audit and runtime knobs to
     Beta.
   - Empty the `issues` lists that 0.3.4 and 0.3.5 closed, and fix the
     restrictions found wrong.
   - Set `reviewed` to the review's date.
   - Regenerate with `make features-page` and `make agent-docs`.
   - Where a row needs gated evidence (a soak row, a record), ask the
     Studio, or leave the row and say what's missing.
2. **Claims carry their caveats**
   ([#2550](https://github.com/reliaburger/reliaburger/issues/2550)). The
   three named claims, then a claims ledger:
   - a table in the PR of every number and claim on the homepage, README
     and agents page;
   - for each, where it's stated in full and whether the homepage
     qualifies it the same way.

   Gaps get fixed in the same batch.
3. **Stale pages fail the suite**
   ([#2552](https://github.com/reliaburger/reliaburger/issues/2552)). It
   lands after batch 1 so it passes on arrival:
   - `features_page.py check` refuses a `reviewed` date older than
     `released`;
   - each comparison page states the release it was checked against, and
     a test enforces the one-minor rule;
   - the whitepaper's version line is checked;
   - `docs/releasing.md` step 10 names all three.

### Wave 2: the front door (after the maintainer's decisions)

4. **The homepage's first screen**
   ([#2549](https://github.com/reliaburger/reliaburger/issues/2549)) from
   the maintainer's copy. Change the hero tests first, and keep the README
   hero in step.
5. **The first install tab**
   ([#2551](https://github.com/reliaburger/reliaburger/issues/2551)). Agent-guided
   setup stays Alpha until its gated exercises land (#2557, 0.3.5), so the
   default is to put "Kick the tyres" first and label the agent tab Alpha.
   If #2557 reaches Beta before this batch, close #2551 instead.
6. **What 1.0 requires**
   ([#2554](https://github.com/reliaburger/reliaburger/issues/2554)): one
   page from the maintainer's criteria, linked from the homepage status
   box, the README status line and the roadmap. A test checks the links
   and that every criterion links its issue.
7. **A place to talk**
   ([#2555](https://github.com/reliaburger/reliaburger/issues/2555)):
   Discussions is already enabled.
   - Add the links (homepage, footer, README and feedback page), with what
     goes where.
   - The maintainer posts the seeds from the drafts, since posting is
     theirs.

### Wave 3: new writing

8. **Three cheap VPSs**
   ([#2553](https://github.com/reliaburger/reliaburger/issues/2553)). The
   walkthrough and its agent playbook.
   - It needs one real run on three rented servers, timed and priced on
     the day. That costs money and needs the maintainer's provider
     account, so the maintainer runs it or approves the spend, and the
     laptop writes the page from the run's log.
   - Recommendation for where it lives: a manual chapter, so it's in the
     binary and the site on merge.
   - It says plainly what waits for #1667 (a public address that fails
     over, automatic certificates).
9. **The book as posts**
   ([#2556](https://github.com/reliaburger/reliaburger/issues/2556)): a
   posts section with an index, a feed, Markdown copies, and the first
   three posts drawn from chapters, each standing alone. A test checks the
   feed, the copies and that each post links its chapter.
10. **The platform fits in your agent's context**
    ([#1681](https://github.com/reliaburger/reliaburger/issues/1681)). The
    concept budget and its growth test already exist
    (`docs/testing/concept-budget.json`).
    - What's left is the measured comparison: tokens and time per gym task
      on Reliaburger against Kubernetes. It comes from the comparison
      harness (#1679, the Studio's in 0.3.5).
    - The claim waits for those numbers. It doesn't ship with estimates.

## The review pass

Before each wave's integration PR, one reviewer reads the changed pages
cold. It's an agent with no part in writing them, given the pages and not
this plan. It checks three things:

- **Each claim against its evidence:** follow every link, check every
  number against its record, and flag any claim with no evidence beside it.
- **The newcomer's read:** can someone who has never heard of Reliaburger
  say, from the first screen, who it's for and what to try first?
- **The style:** [STYLE.md](../book/STYLE.md), British English, and no
  claim stronger than the features page's status for that feature.

The findings go in the integration PR's body with what was done about each.
The maintainer reads the final pages on the site preview before merging.

## Order and timing

Wave 1 can start the day 0.3.5 is tagged, and the first round of
maintainer decisions can start now, in parallel with 0.3.5. Wave 2 follows
the decisions. Wave 3's writing (batches 8 and 9) can run beside wave 2;
its measured parts wait on the VPS run and #1679's numbers. There are no
dates, as for the releases.

## Done when

- Every issue in the milestone is closed, or moved with a reason.
- The features page's `reviewed` date is the review's.
- Every homepage claim carries its evidence and its caveat.
- The stale-page tests are in the suite.
- The review pass's findings are answered in the integration PRs.
