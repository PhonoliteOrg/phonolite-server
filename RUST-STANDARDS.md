# Rust standards

Use this standard when designing, writing, or reviewing a Rust library, service, or command-line tool. Apply it to new code and the responsibility being changed. Keep unrelated restructuring out of a functional change. Keep this document portable across Rust projects. Use self-contained examples here. Put repository paths, concrete application types, dependency choices, and workspace commands in the adopting project's [profile](PROJECT-PROFILE.md).

## Part 1. Principles

### 1.1 Abstraction, specialization, and assembly

Give a shared rule one implementation. Express what varies at the smallest useful boundary. Let the caller that knows the configuration assemble the pieces.

| Design question | Rust expression |
| --- | --- |
| Do these values describe one thing or have to stay valid together? | Give them a struct with named fields. Put operations that maintain their relationship in its inherent `impl`. |
| Do two callers make the same decision? | Put the decision on the value it describes or in a named function. Both callers use it. |
| Does one step vary within a shared workflow? | Let the workflow take a value or a closure for that step. It still owns ordering, cleanup, and failure handling. |
| Does the program own a closed set of alternatives? | Give each alternative an enum variant and use an exhaustive `match` where behavior differs. |
| Can independent implementations supply a capability? | Define a trait around the operations the caller needs. Use a generic bound for static dispatch, or a dyn-compatible trait object when implementations must vary behind one runtime type. |
| Who selects the implementation? | Construct concrete dependencies at the entry point or feature boundary and pass them to the consumer. Use a concrete type directly when it already expresses the contract. |

#### Design from a caller

Write one representative call first. For `table.write_to(&mut output)?`, consider who owns the column names, who guarantees the header precedes the rows, and who chooses the output format.

```rust
use std::io;

struct Table {
    columns: Vec<String>,
    rows: Vec<Vec<String>>,
}

trait TableWriter {
    fn header(&mut self, columns: &[String]) -> io::Result<()>;
    fn row(&mut self, cells: &[String]) -> io::Result<()>;
}

impl Table {
    fn write_to(&self, output: &mut impl TableWriter) -> io::Result<()> {
        output.header(&self.columns)?;

        for row in &self.rows {
            output.row(row)?;
        }

        Ok(())
    }
}
```

A CSV writer owns quoting and delimiters. An HTML writer owns escaping and markup. Document the sequence an implementor can rely on. Here, `write_to` calls `header` once, even for an empty table, then calls `row` in order and stops at the first error. Keep that guarantee on `Table`. A default method on `TableWriter` would let each implementation replace the sequence. If the caller already has encoded bytes to write, `std::io::Write` supplies the necessary contract.

#### Choosing the pieces of a feature

- **What belongs on the struct?** Give fields a common meaning. Keep them private when changing one could invalidate another. Expose the action that preserves the rule, such as `queue.enqueue(job)`, so callers can see what the mutation means. A calculation with just inputs and a result can stay a free function.
- **What earns a trait?** Name a caller and the capability it needs. Identify the actual variation, such as changing the output destination or substituting a clock to test expiry. First check whether an existing trait already expresses the contract. For a destination that only receives bytes, `std::io::Write` already supplies the interface.
- **Where does shared behavior go?** Put the common sequence in one method or function that uses the trait. Keep destination-specific details in each implementation. A default trait method fits when its behavior follows from the trait's own operations and every implementation may reasonably inherit it.
- **How much of the code needs to be generic?** Here, only `write_to` needs the sink. Passing it to that method keeps `Table` an ordinary concrete type. Store a collaborator in a struct when it must live across calls.

#### Builders and fluent configuration

Design the shortest useful call alongside one with meaningful overrides. The first should read naturally with the defaults. In the second, each method should name a choice the reader would otherwise have to look up. A builder is especially useful when several optional parameters share a type or callers would have to pass placeholders to reach the option they want.

Rust's file options give a small example. A backup needs a new file that can be read back after writing. The call spells out those choices, and `open` marks the point where filesystem errors become possible.

```rust
use std::fs::File;
use std::io;
use std::path::Path;

fn create_backup(path: &Path) -> io::Result<File> {
    File::options().read(true).write(true).create_new(true).open(path)
}
```

Use the call sites to decide how the builder works.

- **Start with what is required.** Accept a required input at the point where it becomes natural to supply it. For example, reusable file options take the path at `open(path)`. Give optional settings documented defaults in one place.
- **Name choices in the caller's vocabulary.** Prefer `.timeout(Duration::from_secs(5))` to a bare integer. For several mutually exclusive policies, accept an enum so each selected policy is visible at the call site.
- **Choose the simplest construction that stays valid.** A small struct whose fields are independent can use a literal. A ready-to-use value can offer a consuming `with_…(self) -> Self` method for an optional change. Use a separate builder when a draft can contain a combination the finished type must reject.
- **Make the last verb accurate.** Setters collect configuration. Use `build()` to assemble a value, or an action such as `open()` or `connect()` when the call also acquires a resource. Return a `Result` when that step can fail. Validate relationships between settings once their final values are known.
- **Let ownership match use.** For one-shot construction, setters taking `mut self` can return `Self`, then `build(self)` can move the fields into the result. For reusable settings, setters taking `&mut self` can return `&mut Self` and a terminal operation can borrow the configuration. A conditional option should be straightforward to set in an ordinary `if`.

#### Patterns for readable call sites

Choose a pattern by looking at what the caller has to remember or repeat.

**Named constructors for distinct starting points.** Use a name that explains what the caller is supplying. For example, the standard library lets a caller construct a duration in the units it already has.

```rust
use std::time::Duration;

let interval = Duration::from_secs(2);
assert_eq!(interval, Duration::from_millis(2_000));
```

**Iterator inputs and outputs for collections.** Accept `IntoIterator` when an operation consumes a sequence. The caller can supply an array or a selection from an iterator without collecting an intermediate vector. [Rust IntoIterator](https://doc.rust-lang.org/std/iter/trait.IntoIterator.html)

```rust
let mut selected = Vec::new();
selected.extend([1, 2]);
selected.extend((3..10).take(2));

assert_eq!(selected, [1, 2, 3, 4]);
```

**Entry APIs for lookup followed by mutation.** A map entry lets the caller select a key, initialize a missing value, and update it in one place. Use `or_default()` when the default is meaningful and `or_insert_with` when initialization takes work. [Rust HashMap entry](https://doc.rust-lang.org/std/collections/hash_map/enum.Entry.html)

```rust
use std::collections::HashMap;

let mut counts = HashMap::<&str, usize>::new();
for word in ["red", "blue", "red"] {
    *counts.entry(word).or_default() += 1;
}

assert_eq!(counts["red"], 2);
```

**Outcome enums when success has several meanings.** A queue can accept a job or find that the same job is already pending. If callers act differently, let the operation return a value such as `Result<EnqueueOutcome, QueueError>`. The caller uses `?` for failure and matches `EnqueueOutcome::Added` or `EnqueueOutcome::AlreadyPending` on success.

```rust,ignore
match queue.enqueue(job)? {
    EnqueueOutcome::Added => workers.wake_one(),
    EnqueueOutcome::AlreadyPending => {}
}
```

**An edit handle for changes that belong together.** A transaction can own a set of pending writes. A consuming `commit(self)` publishes the writes together and returns any persistence error. If dropping an unfinished transaction discards its changes, document that guarantee so callers can reason about an early return.

```rust,ignore
let mut edit = store.begin()?;
edit.put(new_key, value)?;
edit.remove(old_key)?;

edit.commit()?;
```

### 1.2 Name the owner

For each invariant, identify the type or module that enforces it. For each resource, identify who may use it, who can change it, and who releases it. Several callers can hold an `Arc` to the same worker. One component still decides when that worker stops accepting jobs.

Decide at construction which callers need the same instance. Two writers can implement the same trait and still own independent queues. If their writes must be ordered together, give them one queue. Preserve that sharing and ordering when splitting a module.

### 1.3 Read from the outside in

A reader should be able to follow a public operation from its signature through its main steps. Use types to show ownership and possible outcomes. Name the points where work can block, fail, or commit. Keep the details of each step with the code that enforces its rules.

### 1.4 Verify consequential API behavior

Check the documentation or source for the version in use when a decision depends on buffer ownership, blocking, cancellation, callback lifetime, or persistence. Record a non-obvious guarantee at the call site where it matters. For a performance change, measure the affected workload and state the input size, build profile, and hardware.

## Part 2. Structure

### 2.1 Modules, crates, and dependency direction

| Responsibility | Owns | Dependency rule |
| --- | --- | --- |
| Entry point | Configuration, construction, startup, exit, and shutdown | Selects concrete adapters and connects them to workflows. |
| Boundary adapter | HTTP, CLI, file-format, or foreign-call conventions | Decodes inputs, calls the operation, and translates its result for that boundary. |
| Workflow | Ordering, decisions spanning multiple operations, and when results become visible | Receives the data and capabilities it uses. Takes a narrow dependency when it needs only one capability. |
| Domain value or rule | Valid states, comparisons, calculations, and transitions | Can be exercised with ordinary Rust values, independently of a router, runtime, or database. |
| Resource implementation | Transactions, connections, native handles, and I/O | Encapsulates its mechanism and exposes the operations callers need. |

These are responsibilities within the program. A small CLI can express several in a single module. Extract a module when a piece has an independent contract, lifecycle, or set of callers. Extract a crate when callers need a separate dependency, build feature, or distribution boundary.

Keep implementation items private. Use `pub(super)` or `pub(crate)` when only the parent or crate needs access. A library can re-export its supported API from `lib.rs` while keeping its module layout private. Before moving an already-public item, check downstream import paths.

#### What belongs in one file?

Start with the concrete type as the unit of organization. Keep its definition, constructors, inherent methods, and trait implementations together while a reader can comfortably follow them in one file. Small supporting types and private helpers belong there too when they enforce the same rules. For example, keeping an error enum beside its `Display` and `Error` implementations lets a reader see what each variant means and which underlying cause it exposes.

For a trait with several implementors, keep the contract and its default methods together. Put each concrete implementation beside the type that supplies it. A blanket implementation that applies to every type meeting a bound generally belongs with the trait.

Aim to keep each hand-written Rust source file at or below **1,000 lines**, counting comments, blank lines, and inline tests. As a file approaches that size, ask which change a reader could make entirely in a child module. If tests account for most of the growth, separate them first. A cohesive file can exceed the guideline when splitting it would make one operation harder to follow.

When a type needs several files, give it a module directory. Put the type, its implementations, and its tests inside that directory. Use `mod.rs` to declare the child modules and re-export the types and functions callers need. Keep the type definition and its constructors together in a child file. Preserve existing import paths when converting a single file into a directory.

A growing archive reader could use the following layout.

```text
archive_reader/
    mod.rs                    module declarations and public re-exports
    reader.rs                 ArchiveReader, its constructors, and core methods
    cursor.rs                 impl Read and impl Seek, which share cursor bookkeeping
    entries.rs                impl ArchiveReader methods for looking up and opening entries
    tests.rs                  tests that exercise reading and seeking together
```

The public interface in `archive_reader/mod.rs` exposes one type.

```rust
mod cursor;
mod entries;
mod reader;
#[cfg(test)]
mod tests;

pub use self::reader::ArchiveReader;
```

Callers inside the crate can write `use crate::archive_reader::ArchiveReader;`. The inherent methods and trait implementations are available on that type. Sibling modules can refer to `super::ArchiveReader`. Keep its fields private to `reader.rs` and use a `pub(super)` method when a sibling needs a state transition that the type owns.

One trait implementation can occupy a whole file when it has its own substantial behavior, helpers, or dependencies. Keep related blocks together when the same change would touch both. In this example, a change to cursor position accounting has one home even though it affects two traits.

### 2.2 Put operations beside their data

Keep construction, validation, and transitions with the type whose invariants they preserve. Let a store own transactional reads and writes, and let a transport own framing and response codes. A second transport should be able to call the same operation and receive the same domain outcome.

Boundary types earn their place when representations or compatibility requirements differ. For example, a wire field may accept a legacy spelling while the domain has one canonical variant. Decode the spelling once on entry. A second struct with the same fields and rules adds a conversion to maintain.

### 2.3 Keep platform and build details at the edge

Place target-specific calls behind a module with a shared Rust contract. Keep `cfg` decisions near implementation selection. Give each feature a defined effect and check the supported combinations affected by a change. Keep generated bindings and vendored source under their existing ownership. Update their generator, upstream patch, or build inputs when making a lasting change.

## Part 3. Code

### 3.1 Files and operations

Name modules for the responsibility a caller would look for. Within a module, present its purpose, types, and primary operations before their private implementation details when practical. Keep the constructor and related methods together. Preserve field order where drop order, ABI, or serialized layout depends on it.

Use iterator chains for clear transformations and a loop when early exit, state changes, or error handling are easier to follow there. Check for an existing parser, retry policy, or queue before writing another.

When a chain passes each item directly to an existing operation, pass the function itself, as in `lines.map(str::trim)`. Use `?` for an unambiguous error conversion. When the operation determines what the failure means, pass a variant constructor such as `.map_err(ImportError::OpenFile)?`. Use a closure when it supplies additional context from the caller. Split the chain at a named intermediate value when the next step serves a different purpose.

#### Signatures and spacing

Use **150 columns** as the formatting width for Rust source files. Set `max_width = 150` in `rustfmt.toml` and use four-space indentation. This width applies to declarations, calls, expressions, and comments. Keep an ordinary function's name, parameters, return type, and opening brace on one line when they fit. When a signature wraps, let `rustfmt` put the parameters on separate lines. Keep descriptive parameter names and use a `where` clause when generic bounds would obscure the inputs and result.

#### Vertical spacing

Use **one blank line when the purpose changes**. Read the statements on either side of a proposed break. “Find the entry” and “update its contents” are two steps. A lookup, its `?`, and a guard that checks the value can all belong to “find the entry.” Choose these breaks while writing or reviewing the code. `rustfmt` handles indentation and wrapping.

| In a function | Where the break goes |
| --- | --- |
| Lookups and guards | Keep a binding with its immediate check. Keep the early exit inside the guard, including `let … else`. Leave a blank line before an independent guard or before the main path resumes. |
| Branches and loops | Separate independent sibling blocks. Keep `else` attached to its `if`. Keep short `match` arms together when they express one choice. |
| Calls and chains | Keep one operation together through its arguments, `.await`, and `?`. If a chain produces data for a different step, bind the result and start the next paragraph where that step begins. |
| State and side effects | Group updates that establish one state. Leave a blank line when work crosses a meaningful boundary, such as finishing a write transaction and then notifying observers. Keep an explicit scope that releases a borrow or lock visible before the work that follows it. |
| Results | Give a tail expression its own paragraph when it assembles or returns the outcome of earlier work. A one-expression method or a guard needs no interior padding. |

Apply the same grouping at file level.

- In `mod.rs`, keep consecutive module declarations together, then leave one blank line before the public re-exports.
- Group imports by origin. Put the standard library first, external crates second, and the current crate and relative modules last. Separate nonempty groups with one blank line.
- Keep related struct fields, enum variants, and short required trait signatures compact. Leave one blank line between a type and its `impl`, between successive `impl` blocks, and between methods with bodies.
- Keep documentation, attributes, and comments directly against the item or paragraph they explain. Use at most one consecutive blank line.

In this example, the guard handles an invalid offset. The next paragraph calculates the end of the window, and the final expression shows exactly which bytes the caller receives.

```rust
fn packet_window(bytes: &[u8], offset: usize, max_bytes: usize) -> Option<&[u8]> {
    if offset > bytes.len() {
        return None;
    }

    let end = offset.saturating_add(max_bytes).min(bytes.len());

    Some(&bytes[offset..end])
}
# assert_eq!(packet_window(b"abcd", 2, usize::MAX), Some(&b"cd"[..]));
# assert_eq!(packet_window(b"abcd", 5, 1), None);
```

### 3.2 Make ownership visible at the call site

| When the operation… | Prefer |
| --- | --- |
| Reads existing data for the duration of the call | A borrow such as `&str`, `&[T]`, or `&Path`. These also accept borrowed views of owned buffers. |
| Updates the caller's state in place | `&mut T` or `&mut self`. Keep the exclusive borrow scoped to the update. |
| Retains, transfers, or consumes a value | An owned parameter or a consuming `self` method. Move existing storage when possible. |
| Returns a view into an existing value | A reference tied to the owner. Return an owned result when it must survive that owner. |
| Needs shared lifetime across threads | `Arc<T>` when the contained type supports the required thread access. Choose synchronization separately according to who writes. |

Use explicit lifetimes when they communicate a relationship the compiler cannot infer. A clone is appropriate for an independent snapshot or a separately owned handle. If a borrow-checker error prompts a clone of a collection, first check whether shortening the borrow or moving the collection expresses the intended lifetime. [Rust Book on references and borrowing](https://doc.rust-lang.org/book/ch04-02-references-and-borrowing.html)

### 3.3 Model valid states and outcomes

Use a newtype when values share a representation but have different identities or units. Use an enum when each state carries different data. For example, a byte range with a known end and one that runs to the end of the file can share a start offset. Only the bounded variant needs to carry an end.

When two facts can change independently, model both. A worker can have a pending stop request while its observed state is still `Running`. At a decoding boundary, decide whether to reject or preserve an unknown external state. Inside the program, list the variants explicitly in a `match` when each new state needs a decision.

An API signature can distinguish absence from failure. This lookup borrows a record from the input, reports an absent key as `None`, and preserves a parse error for a present but invalid value.

```rust
use std::{collections::HashMap, num::ParseIntError};

fn read_retry_limit(fields: &HashMap<String, String>) -> Result<Option<u64>, ParseIntError> {
    fields.get("retry_limit").map(|raw| raw.parse()).transpose()
}

let mut fields = HashMap::new();
assert_eq!(read_retry_limit(&fields), Ok(None));

fields.insert("retry_limit".into(), "0".into());
assert_eq!(read_retry_limit(&fields), Ok(Some(0)));

fields.insert("retry_limit".into(), "unknown".into());
assert!(read_retry_limit(&fields).is_err());
```

For a patch that can keep, clear, or replace a value, model all three operations and test all three through the actual decoder. Implement equality and hashing around the same notion of identity. Give display names and stable identifiers separate fields when a rename should preserve identity.

### 3.4 Errors and resource lifetime

Return `Result<T, E>` for recoverable failure. Use error variants when callers can act differently, preserve the source of wrapped errors, and use `?` to propagate them. Add context where the operation or resource is known. Log at the boundary that handles the failure. Keep credentials and private payloads out of diagnostics.

Let the error type own its message. Store the underlying error and any values needed to explain the failure in the variant. Implement `Display` for its wording, `Error::source` for the cause, and `From` where a source type has one natural translation.

**Keep errors typed all the way to the handler.** Helpers and workflows propagate the original error with `?` or wrap it in a typed variant when they can add meaning. In an HTTP service, the handler owns the status code and decides when to render client-facing text. It may delegate both decisions to a shared HTTP response mapper. Match on the error variant to choose the status, so changing the message wording cannot change the response code.

Reserve `expect` for a proven invariant, with a message explaining what establishes it. Handle invalid input, failed I/O, and closed channels as normal possibilities. An `.ok()` or fallback that discards a failure needs a caller contract that permits losing that distinction.

Bind acquired resources to an owner promptly so early returns release them. Use `Drop` for synchronous cleanup. If callers need to observe a failed flush, commit, or shutdown, expose an explicit operation that returns the result. Keep destructor cleanup safe after partial initialization or an earlier explicit close.

#### Choosing an error type

Start with the caller. Would it retry one failure, prompt for different input, send a particular response, or need to know which operation failed? Look for an existing type that expresses those distinctions.

| Decision | When it fits |
| --- | --- |
| Return an existing error | Its meaning and available details already cover what callers need, and it belongs to a dependency this API can expose. A helper that reads a file can return `io::Result<T>` and preserve `ErrorKind`. |
| Add a variant to an existing error | The same component owns the operation and the new failure. Give the variant the information needed to handle or explain it. When extending a public enum, check callers that match it exhaustively. |
| Define a new error type | A distinct operation or subsystem owns failure cases that existing types cannot express cleanly. For example, a configuration loader can reject conflicting settings after a successful file read. Its error can represent the conflict and also preserve an underlying I/O failure. |

A useful review question is **what would the caller lose if this function returned the existing type?** A recovery decision, meaningful context, or a stable API independent of a storage or transport library can justify a new type. If the proposed wrapper only forwards the same cause and message to the same callers, reuse the existing type. Keep feature-specific variants with the feature that understands them.

### 3.5 Concurrency, cancellation, and shutdown

- Start a task under an owner that can observe completion and failure. Define what happens to its callers if it exits early. Bound queued work where producers can outrun consumers, and specify whether a full queue waits, rejects, or coalesces.
- Say what success means at each await point. If `submit(job).await?` only enqueues a job, return a handle when the caller needs its eventual result. Deliver a recoverable job error to that handle and let the worker process the next job.
- Keep ordinary mutex guards inside short synchronous scopes. To perform I/O, copy or move the inputs out, release the guard, then await. If another task can change the state meanwhile, check the relevant identity or revision before applying the result.
- Treat a deadline as a decision about both the waiting caller and the work. Check the runtime's contract for dropping a task handle. If the work can outlive the wait, retain an owner that will cancel it or observe its completion.
- Move blocking I/O and sustained CPU work off async executor threads. Limit parallel CPU jobs. For interruptible work, check a cancellation signal between bounded steps. Track work that must finish, such as a commit already in progress, through shutdown.
- **Admit expensive work within a budget.** For untrusted requests, bound body bytes, collection counts and field lengths before scanning a catalogue, hashing files, allocating large results or scheduling blocking work. Bound concurrent work per caller and globally; keep the permit until the underlying work finishes, even if the HTTP caller disconnects. Make rejection explicit and test the limit and one item beyond it.
- During shutdown, stop admission, signal active work, and observe completion. If two resources can be closed independently, attempt both closes before propagating a cleanup error. Define what a caller may safely retry after an interrupted write or a lost response.

### 3.6 Durable data, paths, and text

Publish related database mutations in one transaction. For a replacement file, prepare a complete sibling temporary file and use the platform's supported replacement operation. If success promises survival after power loss, also verify the file and directory synchronization guarantees on supported targets. Test interruption at the point where old state becomes new state.

Treat stored and wire formats as contracts. Keep stable field names, numeric units, and enum representations. Test a migration with bytes produced by an older writer, then reopen the result. Pruning requires evidence of absence. A failed scan or unavailable volume is an incomplete observation.

Account-owned records, queues and event histories need explicit count, byte and retention budgets at the store that owns them. Enforce those budgets transactionally on creation and every update path, including background updates. Avoid retaining repeated full snapshots in an event log; delete dependent history with its parent and compact legacy records during migration. Test that rejected writes commit nothing and cleanup preserves unrelated accounts.

For a deferred deletion, recheck the condition that authorized it. If a path can be reused, have the owner verify the current identity and serialize deletion with replacement so an old cleanup request cannot remove a new file.

Use `Path` and `OsStr` for native paths, and choose an explicit encoding at a text boundary. Use byte counts for protocol lengths, UTF-8 boundaries for string slicing, and grapheme boundaries for user-visible character limits. Keep display normalization separate from identity rules.

### 3.7 Document public contracts

Use `///` to answer questions a caller cannot settle from the signature. For a bounded queue, does a full queue make `submit` wait or return immediately? Under `# Errors`, describe the conditions the caller can act on. Use `# Panics` when a public operation can panic under a documented condition. Link related items with rustdoc links and make a representative usage example a doctest when practical. Use ordinary comments to explain a decision whose reason would otherwise be lost.

## Part 4. Rust conventions

### 4.1 Names, conversions, and traits

Use `snake_case` for functions and modules, `UpperCamelCase` for types and variants, and `SCREAMING_SNAKE_CASE` for constants. Prefer conventional ownership verbs such as `as_bytes` for a borrowed view and `into_bytes` for consuming a value. Express units in the type or name when confusing bytes with elements or seconds with milliseconds would change behavior.

Use `From` for infallible value conversions and `TryFrom` when validation can fail. Check lengths and narrowing conversions before allocation or a foreign call. Use checked arithmetic when overflow means the input is invalid. Reserve saturating and wrapping arithmetic for operations whose contract defines that behavior.

Define a trait around a coherent capability and put bounds on the item that needs them. Choose `FnOnce` for a callback consumed by one invocation and `FnMut` when repeated calls can mutate captured state. Add `Send`, `Sync`, or `'static` bounds where the execution or storage contract actually requires them. Document blocking, ordering, and cancellation guarantees implementors must uphold.

### 4.2 Unsafe Rust and foreign interfaces

Keep raw calls in a small boundary module. Expose a safe operation only if it upholds every precondition for every input safe callers can supply. For each unsafe block, use a `// SAFETY:` comment explaining how this call establishes the relevant guarantees. Document the caller's obligations under `# Safety` on public unsafe functions.

For a buffer passed to foreign code, check the element type and alignment, whether the length counts bytes or elements, whether the requested region fits the allocation, and whether the buffer lives through its last foreign use. Check the return code before reading output. Pair creation with the matching native destructor and establish callback quiescence before freeing callback state. Justify any manual `Send` or `Sync` implementation against the foreign library's threading contract. [Rustonomicon on FFI](https://doc.rust-lang.org/nomicon/ffi.html)

For an exported interface, preserve calling convention, symbol names, layout, allocator ownership, and error representation. Keep panics within the unwinding contract of the ABI. Document who must release returned memory and which function releases it.

## Part 5. Process

### 5.1 Applying and reviewing a change

1. Identify the owner and its callers. For a defect, trace the cause and look for other callers making the same decision.
   For a new abstraction, show a representative call, name the state or rule each struct owns, and identify what each trait lets that caller vary.
2. Read the changed signature as a caller. Can it tell what it gives up, what it may retain, and which outcomes need separate handling?
3. Walk through early return, cancellation, and retry. Check who releases each resource and which effects can already be visible.
4. Check affected public paths, wire or stored representations, enabled features, and target-specific code. Record compatibility or migration consequences in the change description.
5. For each externally supplied collection or persisted history, identify its size, concurrency and retention bounds and the owner enforcing each one. Check every mutation path and the client's behavior at the limit.

### 5.2 Verification

Use the project's formatter, compile the affected targets, and run Clippy within the supported feature set. Test the behavior at the narrowest boundary that can reveal the failure. A pure rule can use a unit test. A migration needs an old fixture and the real reader. A shutdown change needs an observable terminal state. Use channels or barriers to reach concurrency test conditions reliably.

Assert the contract through the caller's entry point. For `Table::write_to`, a recording writer can show that an empty table still emits its header and that a failed header prevents row writes. Those assertions remain valid if the loop moves into a private helper.

For defect fixes, identify the case that fails before the fix. For performance changes, compare the same workload before and after. Report which checks ran and identify any checks that require the developer's running environment. Keep repository commands and native build prerequisites in the project profile.
