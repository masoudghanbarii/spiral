---
issue: 4690
pr: 4690
area: verification
status: shipped
date: 2026-12-27
---
# Failed runs must not receive verification scores

A run whose result carries an error (a crash, a timeout, a signal kill) yields
a null verification score with the error attached, and every consumer treats
the null as "no data": the gate refuses as `no_verification_score`, the check
run's phase is neutral with the error named in the summary, and the verifier
fails closed on a head whose diff is empty — an absence-based criterion can no
longer pass vacuously on nothing. The run-level fold keeps describing failed
runs (the documented trajectory exemption), and the averages' inputs never see
a number for a run that did no work.
