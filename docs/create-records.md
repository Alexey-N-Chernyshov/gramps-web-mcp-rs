# `create_records`

Creates several linked objects in one call: a whole register entry (source, citation, place, events, people, families, notes) instead of one `create_*` call per object.

- The creations are **all-or-nothing**: Gramps Web commits them in one transaction (`POST /api/objects/`), or writes none.
- The call is **safe to repeat**: each object gets a handle derived from `idempotency_key`, so the same call made again finds its objects instead of creating them twice. The key is what makes two calls the same: identical records sent under another key are created a second time.
- `attach` adds links to objects that were already in the tree. It is **not part of the transaction**: it runs after it, one object at a time, and can stop halfway. It is **resumable**: the same call made again adds what is missing and nothing else.

## Input

```json
{
  "idempotency_key": "register-12/image-45/marriage-3",
  "records": [
    {"ref": "register", "type": "source", "title": "Marriages 1840-1850"},
    {"ref": "act", "type": "citation", "source": "@register", "page": "f. 12"},
    {"ref": "church", "type": "place", "title": "Saint-Aubin"},
    {"ref": "wedding", "type": "event", "event_type": "Marriage", "date": [14, 2, 1845],
     "place": "@church", "citations": ["@act"]},
    {"ref": "groom-birth", "type": "event", "event_type": "Birth", "date": [3, 5, 1820]},
    {"ref": "groom", "type": "person", "first_name": "Anselme", "surname": "Verdier",
     "gender": 1, "events": ["@groom-birth"]},
    {"ref": "bride", "type": "person", "first_name": "Odile", "surname": "Marchetti",
     "gender": 0},
    {"ref": "couple", "type": "family", "father": "@groom", "mother": "@bride",
     "events": ["@wedding"]}
  ],
  "attach": [
    {"to": "a1b2c3d4e5f6", "type": "person",
     "events": [{"event": "@wedding", "role": "Witness"}], "citations": ["@act"]}
  ],
  "dry_run": false
}
```

| Field             | Meaning                                                                                                                                                                                       |
| ----------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `idempotency_key` | Required. A name for this piece of work, chosen by the caller, at most 200 bytes. The same key with the same input is the same call; a key is never reused for other content, and the same content never sent under two keys. |
| `records`         | The objects to create, at most 100. Each has a `ref` (a local name, unique in the call, at most 64 bytes, no leading `@`), a `type`, and the fields of its type.                              |
| `attach`          | Links to add to objects already in the tree, at most 50 entries, one per object. `to` is the handle of the object, `type` its type.                                                           |
| `dry_run`         | `true` validates the input against the tree and returns the plan (the objects as they would be sent, in order, with their handles) without writing.                                           |

A **link** is either `"@ref"`, a record of the same call, or the handle of an object already in the tree (letters, digits, `_` and `-`, as Gramps makes them). Handles are checked before anything is written, one request per object type. A call holds at most 500 links, `records` and `attach` together: a larger one is refused before any handle is looked up. The order of `records` is free: the tool sorts them so that each object comes after those it links to.

### Fields per type

The simple fields are those of the `create_*` tools. A field given on a type it does not apply to is a problem, not ignored.

| Type       | Fields                                                                                                                                               | Links                                                                               |
| ---------- | ---------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------- |
| `source`   | `title` (required), `author`, `pubinfo`                                                                                                              | `notes`                                                                             |
| `citation` | `page`                                                                                                                                               | `source` (required), `notes`                                                        |
| `place`    | `title` (required), `place_type`                                                                                                                     | `enclosed_by` (the place it lies in), `citations`, `notes`                          |
| `event`    | `event_type` (required, e.g. `"Birth"`), `date` (`[day, month, year]`, 0 for an unknown day or month) or `date_text` (free text), `description`      | `place`, `citations`, `notes`                                                       |
| `person`   | `first_name`, `surname`, `gender` (0 female, 1 male, 2 unknown, 3 other)                                                                             | `events`, `citations`, `notes`                                                      |
| `family`   | none                                                                                                                                                 | `father`, `mother`, `children`, `events`, `citations`, `notes`                      |
| `note`     | `text` (required), `note_type` (default `"General"`)                                                                                                 | none                                                                                |

An entry of `events` is a link, or `{"event": link, "role": "Witness"}`. The default role is `"Primary"` on a person and `"Family"` on a family.

A person's first event with the role `Primary` and the type `Birth` becomes their birth, and likewise for `Death`: the tool sets `birth_ref_index` and `death_ref_index`, which Gramps Web does not compute when it creates a person. Without them the profile shows no birth and a query on `birth.date` misses the person.

Not covered: Gramps IDs chosen by the caller (Gramps Web assigns them, the result returns them), repositories, media, tags, attributes, date ranges and qualifiers, family relationship types. Use the `update_*` tools on the handles the call returns.

### What can be attached

| Type of `to`                | Links                                       |
| --------------------------- | ------------------------------------------- |
| `person`                    | `events`, `citations`, `notes`              |
| `family`                    | `children`, `events`, `citations`, `notes`  |
| `event`, `place`            | `citations`, `notes`                        |
| `source`, `citation`        | `notes`                                     |

A record of the call takes its links in its own fields, not in `attach`: a `to` that is one of the call's own records is a problem. A family's `father` and `mother` cannot be attached: set them with `update_family`.

A `Primary` event of type `Birth` or `Death` attached to a person becomes their birth or death when they had none: Gramps Web recomputes both when a person is updated.

### Validation

The whole input is validated before the first write, and every problem is reported at once (`status: "invalid"`, a list of `problems` naming the record and the field). Nothing is written while there is one. Checked:

- a `@ref` that no record of the call has, or that names a record of the wrong type;
- a handle that is not in the tree, or not under the expected type;
- records that link to each other in a cycle (places enclosing each other);
- a family with the same person as father and mother, a parent also listed as child, a child listed twice; any link listed twice in a list;
- in `attach`, a child that is the father or the mother of the family it is attached to (the family's parents are read with the handle check);
- a date that does not exist (31 February, month 13), both `date` and `date_text`;
- a required field missing, a field that does not apply to the type, a `ref` used twice, the limits above.

Gramps Web accepts most of these as sent (an event reference to an event that does not exist, a family whose father is its mother, a 31 February): they are refused here.

## Result

Once the arguments are read, the result is always a JSON report, also when the call fails (it is then marked as a tool error). Arguments that do not fit the schema never reach the tool: a field it does not know (in a record, an `attach` entry or an event link), a wrong type or a missing `idempotency_key` is answered by the MCP layer in plain text (`failed to deserialize parameters: ...`), one error at a time, and nothing is written.

```json
{
  "status": "ok",
  "message": "Created 8 objects in one transaction. Attach: links added to 1 of 1 object, 0 already held theirs, 0 failed.",
  "records": [
    {"ref": "register", "type": "source", "handle": "3f6c...", "gramps_id": "S0004", "status": "created"}
  ],
  "attach": [
    {"to": "a1b2c3d4e5f6", "type": "person", "status": "added",
     "added": [{"event": "9d41...", "role": "Witness"}, {"citation": "77aa..."}]}
  ]
}
```

| `status`            | What is in the tree                                                                                                                                  | What to do                                                                                   |
| ------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------- |
| `ok`                | Every record, as described, and every link of `attach`.                                                                                              | Nothing.                                                                                     |
| `dry_run`           | Nothing was written. `plan` holds what the call would send.                                                                                          | Call again without `dry_run`.                                                                |
| `invalid`           | Nothing was written.                                                                                                                                 | Fix the `problems`, call again.                                                              |
| `not_created`       | Nothing was written: the creation failed and none of the objects exists (see the caveat on timeouts below).                                          | Call again with the same key (after fixing what `error` names, if it is a refusal).          |
| `conflict`          | Some of the objects exist and others do not: the key was used before with other records. This call wrote nothing.                                    | Read the objects marked `present`; repeat the first call, or use another key for the rest.   |
| `different`         | All the objects exist, but not as this call describes them. Nothing was overwritten. `differences` lists each field: `expected` (the call), `found`. | Use `update_*` to change them, or another key to record something else.                      |
| `unknown`           | Not known: the creation failed and the tree could not be read afterwards.                                                                            | Call again with the same key: it finds out.                                                  |
| `attach_incomplete` | Every record. Some `attach` entries are `failed` (not written) or `unknown` (written or not), each with its `error`.                                 | Call again with the same key: it adds what is missing.                                       |

Status of a record: `created` (by this call), `already_recorded` (by an earlier call with the same key, found as described), `present` / `missing` (in a call that did not succeed), `would_create` (dry run), `unknown`. Each record carries its `handle` and, once it exists, its `gramps_id`.

Status of an attach entry:

| Status            | Meaning                                                                                                                                                       |
| ----------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `added`           | The object holds the links: `added` lists those this call added, `already_present` those it held before.                                                        |
| `already_present` | The object held every link, nothing was sent.                                                                                                                   |
| `failed`          | The write failed and the object, read again, does not hold the links: it was not written.                                                                       |
| `unknown`         | The write failed and the object could not be read again: whether its links were written is not known.                                                           |

A write that fails is never taken at its word: Gramps Web can commit it and still answer 500. The object is read again and the entry reports what it holds. An entry that is `added` with an `error` is such a write: answered with that error, and done.

## How it is safe to repeat

1. Each handle is the first 32 hex digits of a SHA-256 over `idempotency_key`, the type and the `ref`. The same key and `ref` always give the same handle, whatever the rest of the input.
2. All the objects go in one `POST /api/objects/`. Gramps Web refuses the whole request when one handle already exists.
3. Whenever that request fails — a refusal, a 5xx, a timeout, a broken connection — the tool looks the derived handles up (`GET /api/{type}/?handles=...`, one request per type) and reports what the tree holds, not what the HTTP status suggests:
   - all of them exist and hold what the call describes: success, `already_recorded`. This is the second call of a pair, and also the first call when Gramps Web answered 500 **after** committing (a failing search index, a reverse proxy giving up on a long request);
   - none exists: `not_created`, safe to call again;
   - some exist: `conflict`, nothing more is written.
4. "Holds what the call describes" compares the fields this tool can set, in both directions. A field the call gives must be stored as given. A field the call leaves out must be empty in the tree, as the tool would have created it (no author, no date, unknown gender, ...): the same key with less content is `different`, as it is with other content. A link list must hold every link the record gives; it may hold more, since links are added to objects all the time, except a link to another record of the same call that its record does not give, which is a difference too. What Gramps Web adds (Gramps ID, change time, back-references) is ignored, and so is everything this tool cannot set (attributes, tags, media, ...).
5. `attach` reads each object, adds the links it does not hold yet and writes it back with `If-Match` (see [Requirements](../README.md#requirements): the check needs gramps-web-api 3.26 or newer). An object that already holds its links is not written.

## Limits and honest caveats

- **`attach` is not transactional.** When it fails on one object, the records are in the tree and the other objects may have been written. The report says which; the same call finishes the work. An entry is one write: its links are added together or not at all.
- **Before gramps-web-api 3.26 `attach` cannot detect a concurrent edit.** Its write replaces the object it read a moment before, as every `update_*` does there: a change made by someone else in between is lost.
- **100 records per call.** Gramps Web creates them in one request, tens of milliseconds each (10 to 120 ms measured on a desktop machine, depending on the type and the version; more on a small board), so a full call takes seconds. A request of a few thousand objects outlives the timeout of whatever stands in front of Gramps Web and is answered 500 while the objects are being created; the tool copes with that answer, but a smaller call is answered properly. Split a long page into several calls, each with its own key.
- **A timeout can answer before Gramps Web is done.** When something in front of Gramps Web gives up on a request that is still running, the lookup finds nothing yet and the call reports `not_created`; the objects appear when the transaction commits. Calling again with the same key is safe in both cases: it creates the objects, or finds them.
- **A key names one piece of work for ever.** The tool cannot delete or replace what an earlier call with the same key created.
- **Another key is another piece of work.** The same records sent under a different key are created a second time: nothing but the key tells the tool that it has seen them.
- **Two omissions cannot be seen.** The same key with one record removed is reported `ok` for the records that are left (the handle of the missing one cannot be derived without its `ref`), and so is a record that no longer gives a link to an object that was in the tree before the call (that link cannot be told from one added since). Conversely, linking two records of a call to each other afterwards, with an `update_*` tool, makes the same call `different`.
- **500 links per call**, `records` and `attach` together, so that a call cannot ask for thousands of lookups.
- **Deleting an object of an earlier call** makes the same call a `conflict` (some exist, some do not): the tool does not recreate it.
- **Two identical calls at the same time** create one set of objects. The slower one reports `already_recorded`, or `not_created` if SQLite refused its write before the other committed; calling it again gives `already_recorded`.
- **Permissions.** Creating objects needs the Contributor role; a call with a family or with `attach` needs Editor, because a family also edits its members (see [Gramps Web roles](roles.md)). A Contributor sending a family gets `not_created` with Gramps Web's 403: nothing is written. A Contributor sending records without a family, plus `attach`, gets the records created and `attach_incomplete`.
