# Storage and session cleanup

Abyssal keeps local conversation/project data in the selected Abyssal home. Changing a workspace is not deleting its stored history. Use supported session/storage commands rather than removing live data files manually.

Advanced global TOML:
| Key | Factory default | Purpose |
| --- | --- | --- |
| `storage.session_limit` |200| Default maximum session-list results, 1–10000. Does not mean older sessions were deleted. |

Inspect with explain; change only the desired key and reset using `abyss -config reset <key>`. Scratch cleanup lifetime takes effect on restart; other consumers follow their documented timing. Positive durations have the general bounds.

`abyss -storage list` lists kept project storage. `abyss -storage prune` removes eligible data for missing projects, not arbitrary old active projects. Review the list and obtain explicit consent before pruning or deleting a session. Session delete is permanent; compaction is not disk cleanup.

Risk: deleting data can remove conversation/undo information. Do not delete runtime locks or files used by a running Abyssal, or copy a live store as an assumed consistent backup. A different `-db` store is separate from choosing `ABYSSAL_HOME`; confirm the actual intended home/store for maintenance.

## Default and input reference

These are factory values, not a claim about the current user's saved choices. Inspect with explain; use reset to remove a global override. See [value formats](../config/values.md).

| Global key | Factory value | Accepted value / note |
| --- | --- | --- |
| `storage.session_limit` | `200` | Whole number 1–10000 |
