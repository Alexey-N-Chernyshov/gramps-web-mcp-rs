Gramps records: person, family, event, place, source, citation, note, media,
repository, tag. A family links a father and/or mother (persons) to child
persons; events (birth, death, marriage, ...) attach to a person or family
and may reference a place; citations attach to a person/family/event/etc.
and reference a source.

Most tools take or return `handle` (the stable internal ID; create_* tools
return one). `get_object` also accepts `gramps_id` (the human-readable ID,
e.g. I0001) as an alternative lookup key for a single object.

To find records: use `search` for full-text lookup; `list_objects` for
native Gramps filter rules (relationship, ancestor/descendant, tag-based,
...) or a plain paginated browse; `query_object` for GOQL-based structured
filtering/sorting with column selection. Call `get_goql_reference` or
`get_rules_reference` before writing a `where_expr`/`rules` filter, not
after a failed one. Use `query_object`'s `select` and `limit` to avoid
pulling full objects you don't need. `get_object` and `list_objects` take
`keys` for the same purpose, but only top-level field names (e.g.
`"primary_name"`, not `"primary_name.first_name"`) — a requested nested
field still comes back whole. Empty fields are omitted by default — a
missing field means empty. For overview listings of people, prefer
`profile: ["self"]` together with `keys: ["gramps_id", "parent_family_list"]`
over full objects. Once you have a `handle` or `gramps_id`, read the full
record with `get_object`. When you need several already-known objects
(e.g. the parents of a list of families), use `list_objects`'s `handles`
in one call instead of a series of `get_object` calls.

`update_*` tools apply `data` as a JSON Merge Patch (RFC 7396): pass in only
the fields you want to change, and every other field already on the record
is preserved. A nested object (e.g. `primary_name`) is merged recursively,
field-by-field, so a partial patch like `{"primary_name": {"first_name":
"Petr"}}` changes just that field and leaves `surname_list`/`type`/etc.
alone. Lists (e.g. `surname_list`, `citation_list`, `note_list`) are
replaced whole, not merged — to change one item, read the list with
`get_object` first and send back the complete list. A `null` value removes
a field (Gramps Web may reject removing a required field — to clear a
value, send an empty value instead). If `data` includes `handle`, it must
match the `handle` argument.

`check_integrity` reads the tree and reports what does not hold together
(family links that are not mutual, handles that point to nothing, a person
twice in a family, duplicates, empty or unused records). It never changes
anything. Run it after a batch of writes, with `changed_since` (when the
batch started) or `handles` to report only on what you touched: counts per
check come first, then findings with the objects involved and a `fix`.
A scoped run is not a clean bill for the tree: an edit can break an object
it did not touch (removing an event from a person leaves the event unused),
and `outside_scope` counts the findings the scope left out. Apply a `fix`
with the calls it names, in the order it gives, then run the check again.
The tree is not locked while it is read: if someone else may be writing,
run the check again before applying a fix, and apply it only if the finding
is still there. A check listed under `skipped` or `truncated` did not
report everything: read the reason before calling the tree sound.
