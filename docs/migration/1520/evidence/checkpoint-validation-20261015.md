# Archived 2026-10-15 checkpoint

The original checkpoint JSON from the DeepThink branch is retained byte for byte in
[checkpoint-validation-20261015.json.gz](checkpoint-validation-20261015.json.gz).
The [original path](../checkpoint-validation-20261015.json) is now a small index
containing both SHA-256 digests, original/compressed sizes and historical scope.
The archive was decompressed and compared with the unchanged branch Git blob
before replacing the source with the index. Every original check, log and
metadata field remains preserved; no historical result is current validation
or migration completion.

For inspection, decompress into a separate file, then verify its SHA-256 against
`original_sha256` in the index. Historical evidence referencing the old JSON path
must use those verified decompressed bytes when checking its original digest.
The index is not an original execution receipt. This branch's checkpoint differs
from other migration branches; their checkpoint archives are not interchangeable.

This removes an oversized diagnostic payload from production-source scanning
without changing its existing 512 KiB limit or evidence-directory classification.
