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

To record several linked objects at once (a whole register entry: source,
citation, place, events, people, families, notes), use `create_records`
rather than a series of create_* calls. Its records link to each other by
`"@ref"` and to objects of the tree by handle, and are created in one
transaction, or not at all. Give each entry its own `idempotency_key`
(e.g. "register-12/image-45/marriage-3"); after a timeout or an error, call
again with the same key and the same input: nothing is created twice. Never
reuse a key for other content, and never send the same records under
another key: they would be created again. `attach` adds links (events,
citations, notes, children) to objects already in the tree: it runs after
the transaction and is not part of it, so on `attach_incomplete` make the
same call again to finish it. A person's Birth and Death events with the
default role become their birth and death. `dry_run` validates and returns
the plan without writing. The result's `status` and `message` say what was
written and what to do next.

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

`update_*` does not lock the record. On gramps-web-api 3.26 or newer, a
change made by someone else while the call is writing is detected: the patch
is applied again to the new version on its own, and an error starting with
`conflict:` means nothing was written — when it carries the current value of
a list, rebuild your list from that value and call the tool again. Older
servers are written to without that check. On any version, a list you send
replaces whatever was added since you read it: read the record right before
sending a list.
