# Serial input limits

The Rust `Scanner`, `NdjsonScanner`, and `Query` APIs accept opt-in input
limits. The default is `InputLimits::UNLIMITED`.

```rust
let query = Query::open(path, QueryOptions {
    limits: InputLimits::RECOMMENDED,
    ..Default::default()
})?;
```

The recommended profile permits records up to 16 MiB and up to 4,096 fields.
For custom limits, use `InputLimits { max_record_bytes: Some(1024 * 1024),
max_fields: Some(256) }`. Each `None` independently disables that limit;
zero permits no bytes or fields. Limits are inclusive.

- CSV and NDJSON record bytes include everything before the LF that ends the
  record, including CR in CRLF and line breaks in quoted CSV fields. JSON-array record bytes include the object's braces but exclude
  surrounding separators. A CSV record
  over several lines has a limit of 16 MiB even without `InputLimits`.
- CSV fields and JSON members count toward `max_fields`. Members of nested
  objects and members outside the first record's schema also count; members
  inside lists do not.
- Headers and consumed records are checked. Projection cannot hide excess
  fields, and counts use the scanner when limits are enabled. A query limit
  stops consumption; records after that stopping point are not checked.
- Violations return `Error::RecordTooLarge` or `Error::TooManyFields`.
  After a scan-time limit failure, subsequent `advance()` and `count_remaining()`
  calls return that same error. Close the scanner to release resources.

Record size is checked before growing record scratch storage; field count
is checked before decoding or storing excess fields. These limits do not
replace syntax validation. JSON nested more than 1,024 objects deep always
fails. They do not
cap total process memory: read buffers, allocation capacity, retained results,
and other application allocations remain separate costs.

This first implementation covers serial Rust APIs only. Parallel readers and
the C, Python, Node, CLI, and MCP interfaces do not yet expose these settings.
