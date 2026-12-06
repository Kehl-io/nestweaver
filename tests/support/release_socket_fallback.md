# Long-socket MCP qualification matrix

Run `python3 tests/support/release_socket_fallback.py --binary <absolute-native-binary>`
against a locally built candidate. The fixture creates one private daemon,
uses its explicit fallback directory, records endpoint and process identity,
and drains only its own child. A successful run is evidence for this exact
binary; retain the printed evidence directory.

| Clause | Expected | Witness / current reach |
| --- | --- | --- |
| Matching owner, fallback socket | An admin mutation reaches the owned instance and the value can be read back | `release_socket_fallback.py`; baseline 12.3.0 failed before mutation because only overlong paths were probed |
| Invalid bearer | Refused without changing the stored value | Same fixture; reached only after the matching-owner control passes |
| Wrong socket owner | Refuse before mutation | Unit check `fallback_socket_requires_private_owned_real_directories` covers foreign UID and symlink; an endpoint-health mismatch integration witness remains open |
| Client disconnect | A started daemon-owned mutation completes without duplication | `http::tests::timeout_and_disconnect_retain_session_until_blocking_worker_really_finishes` uses a test-only barrier to observe admission before disconnect; this hook is not available in the release binary, so a long-socket integration witness remains open |
| Unknown extension UID | Record a deliberate contract outcome before changing behavior | Current implementation documents application-owned keys; no runtime witness here |
| Alias errors | Refuse conflicting aliases and name the relevant argument | Existing alias-validation tests; long-socket transport not relevant |
| Missing note section | Specify whether a missing heading is an error or a filtered result | Policy remains undecided; no change claimed |
| `_meta` on not-found | Specify the required envelope per result family | Policy remains undecided; no change claimed |
| Restricted caller | Refuse unauthorized mutation without changing the property or echoing the attempted value | `release_socket_fallback.py`; a hosted or local candidate run is still needed |

Do not interpret an overwrite/read-back as proof of exactly-once execution.
