# Wave API fixture

`wave_api.json` records the response shapes observed on 2026-11-24 for
program resolution, wave listing, issue listing, and issue detail. Identifiers
and issue content were replaced with example values. The cursor is deliberately
opaque. Offline tests rely on field shapes and pagination behavior.

`program_repos` is a trimmed `GET /api/wave-programs/{id}/repos?search=…`
response observed on 2026-12-09, with identifiers and repository names replaced
by example values. The outer `id` is the program-repository record; `repo.id`
is the UUID that `/api/issues?repoId=` accepts. The listing paginates by page
number (`page`, `hasNextPage`) rather than by cursor.
