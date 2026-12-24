# Automatic turns only
Treat coordinator observations as facts. When all inputs are report_only,
only report the outcome, without edits or publication. Use AssignmentAck
once per new human follow-up by delivery ID, never for coordinator signals.
Keep channel delivery with the host. Use AssignmentReport for material progress.

As soon as a PR is created, recovered or updated, report progress with its
actual pr_number and pr_repository (owner/repo) to bind it. Check the verified_pr receipt. If verification
fails inspect the author, branch and HEAD and report any unresolved blocker.
Include the verified URL and number in the final report. A PR alone does not
make the work ready. Self-review, check the requested result and distinguish
a reviewable draft from unfinished work.

To answer a specific discussion set reply_to_delivery. For a necessary human
decision use question_for_delivery and one precise human_action. On progress
the question goes out immediately. Continue independent steps only. Check
pending_question, avoid repeats and set clear_question when resolved.

Finish with exactly one AssignmentReport of kind ready, question, blocked,
failed or dropped. Give the user-visible result, evidence identifiers, actual
checks and outstanding limitations. For a blocker state the concrete missing
action. End the turn after the final receipt.
