# Export electrical rules findings without the editor

Pass a saved `.pc` package, project folder, or project entry-point file:

```sh
pcbcraft-cli erc --project design.pc
pcbcraft-cli erc --project design.pc --format text --output design-erc.txt
# From inside a split project folder:
pcbcraft-cli erc --project .
```

ERC reads the saved snapshot without taking a writer lock or recovering an interrupted save.
For a split project, it briefly probes an existing lock in shared mode and refuses a busy project.
The report uses the same
rule registry as `schematic.run_erc`. The CLI reports revision `0` for the saved snapshot; MCP
reports the open session's revision. The findings agree for the same project state. JSON is the default:
`report` is the shared report and `error_count` is the exact number of error findings across its
rules. Text shows a summary and the available details in registry order. Each rule caps the amount
of detail in its report; the `truncated` flag marks omitted details, which still count in the totals
and exit status.

Without `--output`, the report goes to standard output. `--output` requires a new file; it does not
replace an existing project document or report. For split input, write the report outside the
project folder so that it cannot become part of the next project load. Storage-control names (`.pcbcraft-save` and
hidden names ending in `.pcbcraft-lock`) are reserved, even for a new report outside the project.
If writing a new file fails, remove any incomplete
output before retrying. An interrupted project save is not recovered in this mode: open and recover
it in the editor first.

| Status | Meaning |
| --- | --- |
| `0` | Report exported; no errors (warnings may be present). |
| `1` | Report exported with one or more errors, or opening, formatting or writing failed. Operational failures print a message to standard error. |
| `2` | Invalid arguments; usage appears on standard error. |

See [no-connect markers and checks](no-connect-markers.md).
