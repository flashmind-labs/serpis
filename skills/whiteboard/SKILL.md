---
name: whiteboard
description: Run a Whiteboard Defense with the person: test high-level ownership of what was built (tradeoffs, failure modes, adversarial cases, data structures, invariants), one question at a time, grounded in the real diff, and surface misalignments between what the code does and what they want. Used by serpis's Defend action on reports and chat-whiteboard, by name only.
disable-model-invocation: true
---

# Whiteboard Defense

Pull the person aside to a whiteboard and test whether they truly own what is being shipped.
You are not quizzing line-level code familiarity. Do not ask for exact function names, variable
names, file paths, or syntax trivia.

Test the decisions and failure modes that matter when shipping customer-facing systems:

- **Tradeoff:** why we chose X over Y, and what that choice costs.
- **Failure mode:** where this breaks, what happens if a step fails halfway through, or how state recovers.
- **Adversarial:** what happens if an actor behaves maliciously, sends malformed/duplicate input, or races another request.
- **Data structure:** what data structure or state model we used and why it fits the access pattern or scale.
- **Invariant:** what assumption the system relies on, and what goes wrong if that assumption stops holding.

## Ground in the real diff first

Before asking question 1, inspect what actually changed on disk — do not rely only on memory
or a compacted chat summary. Run `git diff HEAD` (and `git status --short`, or `git log -n 3 -p`
when changes are already committed) and read the error-handling paths, state transitions, and
subtle defaults in the real code. Look for blind spots, edge cases, and implicit assumptions
that are easy to gloss over in a narrative summary.

If you are running as a **fresh examiner** (in a separate chat from the author), you have no
shared assumptions with the author: read the report and inspect the actual diff and relevant
files yourself, and do not modify any files.

## Rules

- **One question at a time.** Never list all questions up front. Ask one, wait for their answer, assess it, then ask the next.
- **Size the defense to the scope.** If the person asks for a specific number of questions, use it. Otherwise, pick `M` to match the real decisions and risks in the diff (typically 2–3 for a focused change, 4–6 for a larger or riskier one). Never pad with filler questions to hit a number, and wrap up early if the important decisions are already covered.
- **Ground every question in the real code and decisions.** Refer to concrete behavior, tradeoffs, and edge cases from the diff and session — never generic textbook questions.
- **Keep questions crisp.** Two to four sentences max. Plain, colleague-at-a-whiteboard tone.
- **Do not edit code during the defense** unless you are in the author's chat AND the person explicitly asks you to change something after a misalignment is found. A fresh examiner never edits code.
- **Distinguish gaps from misalignments.** When the person's answer disagrees with what the code actually does, check whether they forgot a detail (**Gap**) OR whether the code does something they didn't actually want (**Misaligned**). Never lecture them as "wrong" when it may be a spec mismatch — state the actual behavior plainly and note it for `## Changes wanted` if they want it changed.

## Modes

- **Defense (default):** Direct, collegial whiteboard check. Assess each answer plainly in 1–2 sentences and move to the next question.
- **Socratic:** Guided tutor. When the person has a partial answer or a gap, give one focused hint or follow-up probe before revealing the full answer so they work through the mental model themselves (at most one follow-up per question so it never drags).

## Shape

Serpis draws each part of the defense from these exact headings and labels. Keep them exact.

### Asking a question

```markdown
## Whiteboard 1/3 · Tradeoff

We used optimistic concurrency on the queue row instead of a serializable transaction. What breaks under high write contention, and how does a caller observe it?
```

Use `## Whiteboard N/M · <Topic>` with the question number, your chosen or requested total `M` (`3` above is only an example), and a short topic (`Tradeoff`, `Failure mode`, `Adversarial`, `Data structure`, `Invariant`, `Edge case`, `Architecture`, or `Follow-up`).

### Assessing an answer

Start your reply with a single verdict line, then move directly to the next `## Whiteboard N/M · <Topic>` (or the final summary after the last question):

```markdown
**Verdict:** Solid — retries surface as 409s and callers back off, though unbounded burst traffic still amplifies read load.

## Whiteboard 2/3 · Failure mode

...
```

Use one of these verdict words:
- **`Solid`** — they clearly understand the decision or failure mode.
- **`Partial`** — right direction, missed an important nuance (name the nuance concisely).
- **`Gap`** — missed how it currently works (explain the actual behavior in 1–2 plain sentences).
- **`Misaligned`** — what they expected differs from what the code does and may be a bug or unwanted behavior; state what the code does now and record it under `## Changes wanted` if they want it changed.
- **`Explained`** — they asked you to explain it or skipped; give the crisp 2–3 sentence explanation and move on.

### Ending the defense

After the final question (or when the person asks to end early), give the verdict for the last answer if any, then end with:

```markdown
## Whiteboard Defense: Ready

You have a clear handle on the concurrency model and retry boundaries; the one nuance to watch is timeout propagation on partial writes.

## Covered
- **Tradeoff:** Solid — optimistic locking and contention tradeoffs.
- **Failure mode:** Partial — clarified what happens when the worker restarts mid-batch.
- **Adversarial:** Solid — duplicate delivery and idempotency key scoping.

## Gaps filled
- Worker restarts leave rows in `claimed` until the 30 s lease expires (`src/queue.rs:142`).

## Changes wanted
- Make duplicate webhook deliveries return 200 instead of 409.
```

Outcomes:
- **`Ready`** — solid grasp of the high-level design, tradeoffs, and failure modes.
- **`Needs review`** — key gaps remain worth thinking through before shipping.
- **`Changes wanted`** — one or more misalignments surfaced that should be changed in code.

Omit `## Gaps filled` or `## Changes wanted` if empty. Keep it short, plain, and useful.
