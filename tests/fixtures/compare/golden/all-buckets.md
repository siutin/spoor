# spoor compare

- **baseline:** `a`
- **target:** `b`

| bucket | count |
|---|---:|
| UNCHANGED | 3 |
| MODIFIED | 2 |
| MOVED | 2 |
| MOVED_MODIFIED | 1 |
| GONE | 2 |
| INTRODUCED | 2 |
| AMBIGUOUS | 1 |

## MODIFIED

- `edit.txt`
- `meta.txt (meta: mode)`

## MOVED

- `mv/old.txt → mv/new.txt`
- `photos → archive (5 files)`

## MOVED_MODIFIED

- `mm/old.bin → mm/new.bin (similarity 0.952)`

## GONE

- `edir`
- `gone.txt`

## INTRODUCED

- `ndir`
- `new.txt`

## AMBIGUOUS

- `["dup.txt"] → ["dup-a.txt", "dup-b.txt"]`
