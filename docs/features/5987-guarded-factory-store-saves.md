---
issue: 5987
pr: 7369
area: factory
status: shipped
date: 2027-01-02
---
# Factory store saves refuse to overwrite unreadable or corrupted state

Saving factory configuration now treats only a genuinely absent file as a fresh start. Saves against unreadable, zero-byte, or corrupted files fail with the original load error and leave the on-disk bytes untouched. Replacing a failed file requires an explicit recovery step that first archives its original bytes to a timestamped location.
