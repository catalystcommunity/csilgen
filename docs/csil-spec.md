# CBOR Service Interface Language (CSIL) Specification

## Version 1.0 (Alpha)

## Table of Contents

1. [Introduction](#introduction)
2. [Language Overview](#language-overview)
3. [CDDL Compatibility](#cddl-compatibility)
4. [Core Syntax](#core-syntax)
5. [Type System](#type-system)
6. [Control Operators](#control-operators)
7. [Metadata Annotations](#metadata-annotations)
8. [Service Definitions](#service-definitions)
9. [Import System](#import-system)
10. [File Options](#file-options)
11. [Code Generation](#code-generation)
12. [Examples](#examples)
13. [Best Practices](#best-practices)
14. [Future Extensions](#future-extensions)

## Introduction

CBOR Service Interface Language (CSIL) is an interface definition language that extends the Concise Data Definition Language (CDDL) as defined in RFC 8610. CSIL maintains (or should eventually) strict superset compatibility with CDDL while adding service-oriented features for modern API development, including service definitions, field metadata, visibility controls, and enhanced code generation capabilities.

### Design Goals

1. **CDDL Compatibility**: Every valid CDDL file is a valid CSIL file
2. **Service-Oriented**: First-class support for defining services and operations
3. **Metadata-Rich**: Comprehensive field annotations for validation, visibility, and dependencies
4. **Code/Doc Generation**: Designed for generating idiomatic code in multiple languages or documentation targets
5. **Type Safety**: Strong typing with extensive validation constraints
6. **Modularity**: Multi-file support with imports and namespacing

## Language Overview

CSIL files use the `.csil` extension and follow CDDL's syntax with extensions. Comments use semicolons:

```csil
;; Single-line comments start with double semicolons
; Single semicolon comments are also supported

;;; Triple-semicolon comments are documentation comments. They attach to the
;;; next definition (rule, field, or service operation) and are carried into
;;; generated output as doc comments (e.g. JSDoc, Rust doc comments).
UserID = int

;; Basic type definition (pure CDDL)
SessionID = int

;; Type with constraints (CDDL control operators)
Username = text .size (3..50)

;; Group definition with metadata (CSIL extension)
User = {
    @description("Unique user identifier")
    @receive-only
    id: UserID,
    
    username: Username,
    email: text,
    ? active: bool .default true
}

;; Service definition (CSIL extension)
service UserService {
    get-user: UserID -> User,
    create-user: User -> UserID / Error
}
```

## CDDL Compatibility

CSIL is a strict superset of CDDL as defined in RFC 8610. All CDDL features are supported:

### Supported CDDL Features

1. **Basic Types**: `int`, `uint`, `float`, `text`, `bytes`, `bool`, `nil`, `any`
2. **Type Definitions**: `name = type`
3. **Group Definitions**: `name = { ... }`
4. **Arrays**: `[* type]`, `[+ type]`, `[? type]`
5. **Maps**: `{ * key => value }`
6. **Choices**: `type1 / type2 / type3`
7. **Ranges**: `1..10`, `1...10`
8. **Occurrences**: `?` (optional), `*` (zero or more), `+` (one or more), `n*m` (range)
9. **Type Choices**: `name /= type`
10. **Group Choices**: `name //= group`
11. **Control Operators**: `.size`, `.regex`, `.default`, `.ge`, `.le`, `.gt`, `.lt`, `.eq`, `.ne`
12. **Socket/Plug**: `$name`, `$$name` (extensibility points)

### CDDL Syntax Examples

```csil
;; Basic types
age = int
name = text
data = bytes
flag = bool
nothing = nil
anything = any

;; Constrained types
port = uint .le 65535
email = text .regex "^[\\w.-]+@[\\w.-]+\\.\\w+$"
password = text .size (8..100)

;; Groups (objects/maps)
person = {
    name: text,
    age: int .ge 0 .le 120,
    ? email: text,      ;; optional field
    * text => any       ;; additional properties
}

;; Arrays
numbers = [* int]           ;; array of integers
non_empty = [+ text]        ;; non-empty array of strings
triple = [3*3 float]        ;; exactly 3 floats
ranged = [1*10 person]      ;; 1 to 10 persons

;; Choices
status = "active" / "inactive" / "pending"
result = int / text / bool

;; Group choice: `//=` adds another record shape (an alternative, not more
;; fields). See "Group Choice Extension (`//=`)".
contact = {
    id: int,
    name: text
}

contact //= {
    email: text
}

;; Socket and plug for extensibility
config = {
    name: text,
    $extensions        ;; socket for extensions
}

my_config = {
    $$config,         ;; plug into config
    custom: int
}
```

## Core Syntax

### Lexical Structure

CSIL uses UTF-8 encoding and follows CDDL's lexical conventions:

- **Identifiers**: Start with letter or underscore, contain letters, digits, underscores, hyphens
- **Keywords**: Reserved words include CDDL keywords plus CSIL extensions
- **Comments**: `;` or `;;` to end of line; `;;;` is a documentation comment that attaches to the following definition
- **Whitespace**: Spaces, tabs, newlines are generally insignificant
- **String literals**: Double-quoted with escape sequences
- **Numeric literals**: Integers, floats, hexadecimal, binary

### Calendar dates and timestamps

Use `date` for a due date, birthday, or other calendar day. Use `timestamp`
for an instant in UTC. Write a date bound as a quoted Gregorian date in
`YYYY-MM-DD` format. The operators `.ge` and `.le` include the bound.
The operators `.gt` and `.lt` exclude it. A bound such as `"2026-02-30"`
is invalid.

```csil
Task = {
    due: date .ge "2026-01-01" .lt "2027-01-01",
    created_at: timestamp,
}
```

Use `cddl_time` only for a peer that sends CBOR tag 1 epoch seconds, for
example a sensor. It uses the same in-memory type as `timestamp` and the same
RFC 3339 text bounds. A float on the wire cannot hold all fractions exactly,
so use `timestamp` when you control both peers.

### Grammar Overview

```ebnf
csil_spec = *import_statement [options_block] *rule

import_statement = include_import / selective_import
include_import = "include" text ["as" identifier]
selective_import = "from" text "include" identifier *("," identifier)

options_block = "options" "{" *option_entry "}"
option_entry = identifier ":" literal

rule = identifier "=" type_expr
     / identifier "/=" type_expr    ; type choice
     / identifier "//=" group_expr  ; group choice
     / service_definition

service_definition = "service" identifier "{" *operation "}"
operation = identifier ":" type_expr direction type_expr
direction = "->" / "<-" / "<->"
```

## Type System

### Primitive Types

CSIL inherits all CDDL primitive types:

| Type | Description | Example |
|------|-------------|---------|
| `int` | Signed integer | `42`, `-17` |
| `uint` | Unsigned integer | `42`, `0` |
| `float` | Floating point | `3.14`, `-0.5` |
| `text` | UTF-8 string | `"hello"` |
| `bytes` | Byte string | `h'DEADBEEF'` |
| `bool` | Boolean | `true`, `false` |
| `nil` | Null value | `nil` |
| `any` | Any valid CBOR | - |

### Composite Types

#### Groups (Objects/Records)

Groups define structured data with named fields:

```csil
User = {
    id: int,
    username: text,
    email: text,
    ? profile: Profile,      ;; optional field
    * text => any           ;; additional properties
}
```

#### Arrays

Arrays are ordered sequences of elements:

```csil
;; Array of integers
numbers = [* int]

;; Non-empty array
required_items = [+ text]

;; Fixed size array
coordinate = [2*2 float]  ;; exactly 2 floats

;; Array with mixed types
mixed = [int, text, bool]
```

#### Maps

Maps are key-value collections:

```csil
;; String to integer map
scores = {* text => int}

;; Typed key-value pairs
config = {* ConfigKey => ConfigValue}
```

#### Choices (Unions)

Choices represent alternative types:

```csil
;; Simple choice
status = "pending" / "approved" / "rejected"

;; Type union
value = int / float / text / bool

;; Complex choice
response = Success / Error / Redirect
```

`status` above (every arm a literal) and `value`/`response` (at least one
non-literal arm) are the two wire shapes every generator agrees on — a
bare-literal enum vs. a `[variant_index, value]` tagged sum, respectively. See
"Choices: enum vs. union on the wire" in `cbor-wire-contract.md` for the
normative, byte-level rule (including the mixed-literal-kind and encode-order
edge cases).

#### Named numbers

Use a CDDL group enumeration to assign a number to each member.

```csil
RpErrorCode = &(application_user_limit: 7, account_rate_limited: 42)
RpError = { code: RpErrorCode, message: text }
```

To reuse a group, declare `codes = (busy: 7, denied: 42)` and
`Code = &codes`. A member must have a name and an integer literal.

Use the named member in application code. For example, assign
`api.RpErrorCodeApplicationUserLimit` to a Go field. The CBOR encoder writes
the assigned integer. The text label for this member is
`application_user_limit`. Give each member a unique name and integer.
Keep the assigned numbers when you reorder members. Reserve the number of a
removed member to prevent old data from acquiring a different meaning.

The generator supplies both conversions. Use the generated API to get the
assigned integer from a member or to find a member by its integer. The following
example uses TypeScript.

```ts
import { RpErrorCode, RpErrorCodeNumbers } from "./types.gen.ts";

const member = RpErrorCode.ACCOUNT_RATE_LIMITED;
const number = RpErrorCodeNumbers.numberFromEnum(member); // 42n
const decoded = RpErrorCodeNumbers.enumFromNumber(number); // same member
```

All four TypeScript targets export a constant object and a type with the
same name. Use `RpErrorCode.APPLICATION_USER_LIMIT` as a value and
`RpErrorCode` as a type. With the default `.ts` imports, Node 22.18 or
later can load the generated source directly.

TypeScript returns a `bigint` to preserve all signed 64-bit values. For the
reverse lookup, pass a `bigint` or a safe integer `number`. The following
table shows the generated API for an enum named `Code`.

| Language | Member to integer | Integer to member |
| --- | --- | --- |
| C | `csil_Code_to_number(member, &n)` | `csil_Code_from_number(n, &member)` |
| C# | `member.ToNumber()` | `CodeNumbers.FromNumber(n)` |
| Dart | `member.wireNumber` | `Code.fromNumber(n)` |
| Elixir | `Code.to_number(member)` | `Code.from_number(n)` |
| Go | `member.ToNumber()` | `CodeFromNumber(n)` |
| Java | `member.toNumber()` | `Code.fromNumber(n)` |
| Kotlin | `member.wireNumber` | `Code.fromNumber(n)` |
| OCaml | `code_to_number member` | `code_of_number n` |
| PHP | `Code::toNumber($member)` | `Code::fromNumber($n)` |
| Python | `member.wire_number` | `Code.from_number(n)` |
| Ruby | `Code.to_number(member)` | `Code.from_number(n)` |
| Rust | `member.to_number()` | `Code::from_number(n)` |
| Swift | `member.wireNumber` | `Code(wireNumber: n)` |
| TypeScript | `CodeNumbers.numberFromEnum(member)` | `CodeNumbers.enumFromNumber(n)` |
| Zig | `member.to_number()` | `Code.from_number(n)` |

For an undeclared number, C returns false and Go returns an error. Kotlin,
OCaml, Rust, Swift, and Zig return an empty optional value. The other
targets raise an error.

A quoted choice such as `"busy" / "denied"` sends the selected text.
By default, `csilgen lint DIR` reports a warning for each such choice.
Set `lint_text_enums` in the file options to change the severity.

#### Type Choice Extension (`/=`)

`/=` follows RFC 8610's socket-extension semantics (CDDL §3.8), not a plain
assignment:

```csil
;; Standalone: `/=` with no `=` base for the same name is sugar for `=` with a
;; choice — `Status /= "pending" / "approved"` alone is exactly `Status =
;; "pending" / "approved"`.
Status /= "pending" / "approved"

;; Extension: a `/=` whose name matches an EXISTING `=` (or an earlier `/=`)
;; rule APPENDS its arms to that name's choice, in declaration order, with the
;; original `=` base always becoming arm 0. This works across `include`d
;; files too — a base file can declare `Status = "pending"` and a file that
;; includes it can extend it with `Status /= "approved" / "rejected"`.
Status = "pending"
Status /= "approved" / "rejected"
;; ...is equivalent to: Status = "pending" / "approved" / "rejected"
```

A genuine collision — two real `=` (or `service`) definitions sharing a name —
is **not** an extension; it is a hard `DuplicateRule` validation error. Only
`/=` and `//=` rules merge; repeating `=` never does. This also applies when the
two definitions are in one included file.

#### Group Choice Extension (`//=`)

`//=` follows CDDL (RFC 8610 §3.8): it adds another **group** (record shape) as an
alternative. It does not add fields to the existing record.

```csil
Contact = { id: int, name: text }
Contact //= { id: int }
Contact //= { email: text } // { phone: text }
;; ...is equivalent to:
;; Contact = { id: int, name: text } // { id: int } // { email: text } // { phone: text }
```

The result is a union of records. Its base must be a record or a union of records.
A `//=` on a scalar type or a service is a `DuplicateRule` error. A `//=` with no
`=` base becomes the base itself, as for `/=`.

**Arm order.** The order of the arms is part of the wire contract, because each
arm's union `variant_index` is its place in this order (see
[`cbor-wire-contract.md`](cbor-wire-contract.md), "Choices"):

1. The base (`=`) rule is always arm 0.
2. Then the `//=` arms of the file that includes, in their order in that file.
3. Then the `//=` arms of each included file, in `include` order. The resolver
   puts the rules of an included file after the rules of the file that includes it.

An encoder that must select the arm for a plain value that does not carry its
arm (for example a TypeScript object) uses the first arm in this order whose
required fields are all present. The test
`test_group_choice_extension_across_include_merges_in_declaration_order` and the
`tests/interop/wire-vectors` fixture check this order in every language.

**Recommendation: do not use `//=`.** The order of arms then depends on which
file declares an arm and on the order of `include` lines. If you move an arm,
add an arm before another arm, or change an include, the variant index of the
other arms changes, and peers that were generated from the old schema read the
wrong arm. Also, an encoder that selects the first arm that fits can use an earlier
arm for a value that you meant for a later arm, when the earlier arm has fewer
required fields. Use one record with a kind field, or named records as the arms
of an operation output (`op: Req -> Created / Rejected`), where the reply variant
selects the arm by name. Lint rule `lint_record_unions` warns about each union of
inline records.

## Control Operators

Control operators constrain types with additional validation rules:

### Size Constraints

```csil
;; Exact size
username = text .size 10

;; Size range
password = text .size (8..100)

;; Minimum size
description = text .size (10..)

;; Maximum size  
summary = text .size (..500)
```

### Value Constraints

```csil
;; Comparison operators
age = int .ge 0 .le 120       ;; 0 <= age <= 120
priority = int .gt 0 .lt 10    ;; 0 < priority < 10
exact = int .eq 42             ;; must equal 42
not_zero = int .ne 0           ;; must not equal 0

;; Multiple constraints can be chained
score = float .ge 0.0 .le 100.0
```

### Pattern Matching

```csil
;; Regular expression
email = text .regex "^[\\w.-]+@[\\w.-]+\\.\\w+$"
phone = text .regex "^\\+?[1-9]\\d{1,14}$"

;; Multiple patterns (must match all)
identifier = text .size (3..20) .regex "^[a-zA-Z][a-zA-Z0-9_]*$"
```

### Default Values

```csil
User = {
    name: text,
    ? active: bool .default true,
    ? role: text .default "user",
    ? timeout: int .default 30
}
```

### Encoding Constraints (Planned)

```csil
;; JSON-specific encoding
json_data = text .json

;; CBOR-specific encoding
cbor_data = bytes .cbor

;; CBOR sequence
cbor_seq = bytes .cborseq
```

## Metadata Annotations

CSIL extends CDDL with rich metadata annotations for fields and types. Annotations start with `@` and appear before field definitions.

### Visibility Annotations

Control field visibility in different contexts:

```csil
User = {
    @description("Internal database ID")
    @receive-only
    id: int,
    
    @description("Username chosen by user")
    @send-only
    username: text,
    
    @description("Email for notifications")
    @bidirectional  ;; default, can be omitted
    email: text,
    
    @description("Admin notes")
    @admin-only  ;; custom visibility
    ? notes: text
}
```

### Validation Annotations

Additional validation constraints beyond control operators:

```csil
Product = {
    @min-value(0)
    @max-value(1000000)
    price: int,
    
    @min-length(10)
    @max-length(1000)
    description: text,
    
    @min-items(1)
    @max-items(10)
    categories: [* text],
    
    @description("Stock must be non-negative")
    @min-value(0)
    stock: int
}
```

### Dependency Annotations

Express field dependencies and conditional requirements:

```csil
Document = {
    content_type: text,
    
    @depends-on(content_type = "text/plain")
    ? text_content: text,
    
    @depends-on(content_type = "application/pdf")
    ? pdf_content: bytes,
    
    @depends-on(content_type = "image/jpeg")
    ? image_data: bytes
}

Payment = {
    method: "card" / "bank" / "crypto",
    
    @depends-on(method = "card")
    ? card_number: text,
    
    @depends-on(method = "bank")
    ? account_number: text,
    
    @depends-on(method = "crypto")
    ? wallet_address: text
}
```

### Documentation Annotations

Human-readable descriptions for generated documentation:

```csil
@description("User account information")
User = {
    @description("Unique identifier assigned by the system")
    id: int,
    
    @description("Display name shown to other users")
    name: text,
    
    @description("Contact email (verified)")
    email: text
}
```

### Custom Annotations

Extensible metadata for generator or context specific hints, such as tags that should be in generator outputs:

```csil
User = {
    @custom-validator("checkUsername")
    username: text,
    
    @db-index(unique: true)
    email: text,
    
    @json-name("created_at")
    @xml-attribute
    created: int
}
```

## Service Definitions

CSIL's primary extension over CDDL is first-class service definitions for RPC and API specifications.

### Basic Service Syntax

```csil
service ServiceName {
    operation-name: InputType -> OutputType,
    another-operation: Request -> Response / Error
}
```

### Operation Directions

CSIL describes the *shapes* of messages each direction carries; the implementer's protocol handles framing. Three operation directions:

```csil
service ExampleService {
    ;; Unidirectional (request-response): client sends Request, gets Response.
    get-data: Request -> Response,

    ;; Bidirectional: over the one connection (e.g. WebSocket/TCP), the client
    ;; sends messages of `Topic` and receives messages of `Update`. Either side
    ;; may send at any time; the union of message kinds lives inside the
    ;; declared types (typically a `/=` type choice) — there is no separate
    ;; streaming/subscription primitive, just two message types flowing.
    subscribe: Topic <-> Update,

    ;; The client sends an event. The server sends no reply.
    publish: Topic ->,

    ;; Reverse: server pushes `Acknowledgment` to the client over an already-
    ;; open connection. Rarely used; only meaningful over a persistent channel.
    notify: Event <- Acknowledgment
}
```

#### What generators emit for each direction

CSIL generators only emit **shapes and routing** — never the wire. The implementer wires the generated handler/router to their connection (WebSocket, TCP, request/response, whatever):

| Direction | Server side | Client side |
|---|---|---|
| `Input -> Output` | RPC handler that returns `Output` | RPC method |
| `Input ->` | Channel handler that receives `Input` | Send an event without a reply |
| `<->` | Inbound handler for `Input` + outbound encoder for `Output` | Inbound handler for `Output` + outbound encoder for `Input` |
| `<-` | Outbound encoder for `Output` only | Inbound handler for `Output` only |

Use `input: InputFrame ->` to send a message from the client to the server.
End the operation with a comma or the closing brace of the service.
The form `input: InputFrame -> nil` defines an RPC with a null reply.
Use the RPC dispatcher for that operation.

A *router* function decodes inbound bytes for the channel and dispatches to the right handler. *Encoders* return `(op, bytes)` for the implementer to put on the wire — `op` is the CSIL operation name exactly as written (kebab-case), never a case-transformed or method-cased derivative. Generators never open, frame, or close the connection.

The TypeScript generator additionally accepts `ts_bidirectional_transport: "connection"` (default) or `"rpc"` in the CSIL options block. `"connection"` is the handler+router shape above; `"rpc"` is a degraded poll model (`checkOp(): Promise<Output[]>` + `sendOp()`) that rides the unary transport for environments without a persistent channel. `ts_ws_base_url` is a hint constant. It also accepts `import_extension: "ts"` (default) | `"js"` | `"none"`, controlling the extension on every relative import specifier the generator emits between its own generated modules (types/codec/client/server/index barrel) — `"ts"` targets Node ESM + `nodenext` with no extra `tsc` flags, `"js"` matches what a `tsc` build actually writes to disk (for a drop-in on an older TypeScript or a plain `tsc`-build consumer), and `"none"` omits the extension entirely. An unrecognized value is a hard generation error (same validate-early idiom as `decimal_mapping`). These options are TypeScript-specific; other generators ignore them.

Generators with an async language surface (Rust, TypeScript, Python, C#, Kotlin, Swift, Dart) also accept `client_style: "sync"` | `"async"` | `"both"` (default `"both"`) in the options block, selecting which typed-client surface is emitted. `"both"` emits the sync client plus an async twin whose symbols carry an Async marker (e.g. `client_async.py`, `ClientAsync.gen.cs`); `"async"` emits the async client alone at the canonical module path as a drop-in; `"sync"` omits the async twin. Only the transport seam changes shape — the generated codec stays synchronous in every style. Unrecognized values are a hard generation error.

### Error Handling

Operations can return multiple possible types using choices:

```csil
service UserService {
    ;; Success or error
    create-user: CreateRequest -> User / ValidationError / ServerError,
    
    ;; Multiple success types
    get-user: UserID -> User / UserProfile / NotFound,
    
    ;; Optional response
    delete-user: UserID -> Success / Error
}
```

When every arm of a unary output is a rule name or a built-in type, as above, the
RPC reply carries a `variant` with the name of the chosen arm, and the client
selects the arm from it (see [`csil-rpc-transport.md`](csil-rpc-transport.md)).

#### Inline arms make one union value

An operation input or output with an inline arm has no reply variants:

```csil
service Lookup {
    read-counts: Holder -> { * text => int } / Err,
}
```

The variant names the chosen arm by its rule name, and an inline arm has no rule
name. So every generator treats such a boundary exactly like a named union:
`read-counts` behaves as if the schema had `LookupReadCountsOutput = { * text => int }
/ Err` and `read-counts: Holder -> LookupReadCountsOutput`. The generated type is
`<Service><Op>Output` (or `<Service><Op>Input`), and the generator adds a digit when
that name is taken. The payload is the union encoding `[variant_index, value]`.

It must be so for two reasons:

- **One wire form in every language.** Before, Rust exposed the whole union, but C
  and Zig kept only the first arm, so an `Err` reply from a Rust server could not
  be received in C. A named union already has one wire form and one
  implementation in all 14 languages.
- **No invented variant names.** Another possible design gives the inline arm an
  invented rule name, so that the reply has variants. But then a name that is not
  in the schema goes on the wire, and it changes if the generator changes how it
  makes names.

Lint rule `lint_union_boundaries` warns about such boundaries. To get
reply-variant dispatch, give each arm a rule name.

### Complex Service Example

```csil
;; E-commerce order service
service OrderService {
    ;; Query operations
    get-order: OrderID -> Order / NotFound,
    list-orders: ListRequest -> OrderList / Error,
    search-orders: SearchQuery -> SearchResults / Error,
    
    ;; Mutations
    create-order: CreateOrderRequest -> Order / ValidationError / Error,
    update-order: UpdateOrderRequest -> Order / ValidationError / NotFound,
    cancel-order: CancelRequest -> CancelResponse / Error,
    
    ;; Real-time subscriptions
    watch-order: OrderID <-> OrderUpdate / Error,
    subscribe-events: EventFilter <-> OrderEvent
}
```

### Service Composition

Services can be modular and reference shared types:

```csil
;; Common types
include "common/types.csil"
include "common/errors.csil"

;; Authentication service
service AuthService {
    login: Credentials -> Session / AuthError,
    logout: SessionID -> Success / Error,
    refresh: RefreshToken -> Session / AuthError
}

;; User service (uses auth types)
service UserService {
    @auth-required
    get-profile: SessionID -> UserProfile / AuthError / NotFound,
    
    @auth-required  
    update-profile: UpdateProfileRequest -> UserProfile / AuthError / ValidationError
}
```

## Import System

CSIL supports modular specifications through imports.

### Include Imports

Basic file inclusion:

```csil
;; Simple include
include "types/user.csil"
include "types/product.csil"

;; Include with alias to avoid naming conflicts
include "v1/api.csil" as v1
include "v2/api.csil" as v2

;; Use aliased types
user_v1 = v1.User
user_v2 = v2.User
```

### Selective Imports

Import specific types from a file:

```csil
;; Import only what you need
from "common/types.csil" include UserID, ProductID, OrderID
from "common/errors.csil" include ValidationError, NotFound

;; The imported types are now available
order = {
    id: OrderID,
    user_id: UserID,
    product_id: ProductID
}
```

### Import Resolution

Use `csilgen validate --input FILE` to check the schema after import
resolution. A type reference can use a built-in type, a type declared later
in the file, or an imported type. An unknown type is a validation error.

Use `csilgen linted-validate --input FILE` to also lint each source file
after validation succeeds. Each file uses its own lint options. Add
`--fail-on-warnings` to make a lint warning return exit status 1.

1. Relative paths are resolved from the current file's directory (falling back
   to any additional search paths the caller registered).
2. An absolute path is checked directly on the filesystem.
3. Circular imports (a file that transitively includes itself) are detected
   and reported as a hard `Circular dependency detected` error — there is no
   forward-declaration escape hatch; restructure the files so the cycle does
   not exist (e.g. move the shared type both sides need into a third file they
   both include).

#### Include-guard semantics (diamond dependencies)

A rule merges into the consuming spec **at most once**, even when the same
underlying file is reached by more than one include path:

- **Diamond includes.** If `entry` includes both `mid` (which itself includes
  `common`) and `common` directly, `common`'s rules are merged exactly once —
  by the rule's *true origin* (the file that actually defines it with `=`, not
  whichever file re-exported it), not by which include statement happened to
  reach it first. This holds regardless of include order.
- **Plain include + selective import of the same file, unaliased.** `include
  "f.csil"` and `from "f.csil" include X` (in either order) dedupe together —
  `X` is merged once, not twice.
- **Aliased includes are fully materialized.** `include "f.csil" as ns` puts
  every rule from `f.csil` under the `ns.`-prefixed name regardless of whether
  the same underlying rules already arrived unaliased (or under a different
  alias) elsewhere — an alias produces a genuinely separate, fully-populated
  namespace, not a reference to the unaliased copy. Mixing an aliased include
  of a file with an unaliased selective import of the same file therefore
  intentionally keeps **both**: they are different final names (`ns.X` vs
  `X`), not a diamond.
- **Genuine name collisions still error.** Two *different* source rules that
  happen to resolve to the same final name (not a diamond of the *same*
  origin) are left in place for validation to catch: `validate_spec` (and so
  every CLI path that validates — `validate` and `generate` both call it)
  reports a `DuplicateRule` error rather than silently keeping one and
  dropping the other.

### Multi-file Example

```csil
;; File: types/base.csil
ID = text .size (10..20)
Timestamp = int .ge 0

;; File: types/user.csil
include "base.csil"

User = {
    id: ID,
    username: text,
    created: Timestamp
}

;; File: services/user-service.csil
include "../types/user.csil"

service UserService {
    get-user: ID -> User
}
```

## File Options

CSIL files can include an options block for file-level configuration:

```csil
options {
    package: "com.example.api",
    version: "1.0.0",
    namespace: "UserAPI",
    go_package: "github.com/example/api/user",
    lint_text_enums: "warn"
}

;; Rest of the CSIL definitions
User = { ... }
```

Common options:
- `package`: Package/module name for generated code
- `version`: API version
- `namespace`: Namespace for generated types
- `*_package`: Language-specific package names (`go_package`, `java_package`,
  `kotlin_package`), `go_module` for the Go module path
- `package_name` / `package_version`: package coordinates (name and version)
  used when emitting publishable packages (see `emit_packages` below)
- `emit_packages`: a **per-language list** of target languages that should emit a
  self-contained, publishable package — not just source — e.g.
  `emit_packages: ["go", "typescript"]`. A target emits its native package
  manifest(s) and layout (go.mod, Cargo.toml, package.json, pyproject.toml,
  `*.gemspec`, mix.exs, pom.xml, build.gradle.kts, `*.csproj`, dune-project,
  Package.swift, pubspec.yaml) only when its language is in the list; otherwise its
  output is unchanged (source only). See
  [Self-contained packages](./self-contained-packages.md) for the full per-language
  table and coordinates.
- Custom generator-specific options

Option values may be strings, numbers, booleans, or **arrays** (e.g.
`emit_packages: ["go", "rust"]`); entries in the block are comma-separated.

### Lint options

Set a lint option to `"off"`, `"warn"`, or `"error"` in the file that
declares the rule. Each imported file uses its own options.
`csilgen linted-validate --input FILE --fail-on-warnings` returns exit
status 1 for a warning or an error.

| Option | Default | What the linter checks |
| --- | --- | --- |
| `lint_rule_names` | warn | Type and service names use PascalCase, such as `UserID`. |
| `lint_field_names` | warn | Bare field names use snake_case, such as `user_id`. |
| `lint_operation_names` | warn | Operation names use kebab-case, such as `hello` or `get-user`. |
| `lint_unused_rules` | off | A type has a reference in this file. Services and types can be public entry points. The check skips services. |
| `lint_text_enums` | warn | An enum sends a text label. |
| `lint_doc_comments` | warn | A definition uses the CSIL documentation comment extension (`;;;`). |
| `lint_rule_length` | warn | A rule name exceeds 64 characters. |
| `lint_zero_minimum` | warn | A minimum length or item count is zero. |
| `lint_empty_service` | warn | A service has no operations. |
| `lint_nesting_depth` | warn | A type exceeds five levels of nesting. |
| `lint_name_collisions` | warn | Two rule names differ only in case, `_` or `-`, such as `Value` and `value`. Generators rename the later rule to `<Name>Type` where both names become one identifier. |
| `lint_record_unions` | warn | A rule is a union of two or more inline records (from `//=` or `//`). The variant index of each arm depends on declaration order across files. |
| `lint_union_boundaries` | warn | An operation input or output is a choice with an inline arm, such as `Ev -> {* text => int} / Err`. The reply has no variant. Name each arm to get reply-variant dispatch. |

## Code Generation

CSIL is designed for code generation across multiple target languages.

### Generator Capabilities

Generators can produce:

1. **Data Models**: Classes, structs, interfaces for types
2. **Serialization**: JSON, CBOR, Protocol Buffers, etc.
3. **Validation**: Runtime validation based on constraints
4. **Client SDKs**: Service clients with type safety
5. **Server Stubs**: Service interfaces and base implementations
6. **Documentation**: API docs, OpenAPI/Swagger specs
7. **Schema**: JSON Schema, XML Schema, etc.

### Language Support

The standard installation provides 17 output generator targets and the `noop`
test target. The targets that are available to the CLI depend on the installed
WASM files.

- **Rust**: Structs with serde, a per-type CBOR codec, and a typed client/server (`-typesonly` / `-client` / `-server` sub-targets)
- **TypeScript**: Interfaces, a transport-agnostic client, and server handlers. Four targets:
  - `typescript` — emits everything (types + client + server)
  - `typescript-typesonly` — interfaces and type aliases only
  - `typescript-client` — types plus a typed client (`client.gen.ts`)
  - `typescript-server` — types plus handler interfaces and a `dispatch` helper (`server.gen.ts`)
- **Python**: Dataclasses, optionally with pydantic (`use_pydantic` option) (`-typesonly` / `-client` / `-server` sub-targets)
- **PHP**: PHP 7.x classes, Composer package layout, typed clients, and server routers (`-typesonly` / `-client` / `-server` sub-targets)
- **Go**: Structs with tags (`-typesonly` / `-client` / `-server` sub-targets)
- **Java**: POJOs with annotations
- **C#**: Classes with attributes (`-client` / `-server` sub-targets)
- **C**: Structs + a generated CBOR codec (C11, no dependencies)
- **Swift**: Structs with a generated `Codec` (not `Codable` — see `cbor-wire-contract.md`)
- **Kotlin**: Data classes
- **Zig**: Structs + a generated codec (Zig 0.14)
- **OCaml**: Records/variants + a generated codec
- **Elixir**: Structs + a generated codec
- **Ruby**: Classes + a generated codec
- **Dart**: Classes + a generated codec (Flutter-compatible)
- **OpenAPI**: OpenAPI 3.0 specifications
- **JSON Schema**: JSON Schema draft 7+

Each of the 15 language targets emits a self-contained CBOR codec for each
type. It also emits a typed client and server that use a byte transport
interface. See `cbor-wire-contract.md`.

### Generation Examples

```bash
# Generate Rust code
csilgen generate --input api.csil --target rust --output ./src/generated/

# Generate TypeScript
csilgen generate --input api.csil --target typescript --output ./src/api/

# Generate OpenAPI specification
csilgen generate --input api.csil --target openapi --output ./docs/

# Generate more than one target
csilgen generate --input api.csil --target rust --output ./generated/rust/
csilgen generate --input api.csil --target python --output ./generated/python/
```

### Generator Directives

Control code generation with annotations:

```csil
@rust-derive("Debug, Clone, Serialize, Deserialize")
@typescript-readonly
User = {
    @rust-skip
    @typescript-type("string | number")
    id: ID,
    
    @python-field(validator="validate_email")
    email: text
}
```

## Examples

### Simple Data Model

```csil
;; Basic user model
UserID = int .ge 1
Email = text .regex "^[\\w.-]+@[\\w.-]+\\.\\w+$"

User = {
    id: UserID,
    email: Email,
    name: text .size (1..100),
    ? age: int .ge 0 .le 120,
    ? tags: [* text]
}
```

### REST API

```csil
;; RESTful CRUD API
service UserAPI {
    ;; GET /users
    list-users: ListRequest -> UserList,
    
    ;; GET /users/{id}
    get-user: UserID -> User / NotFound,
    
    ;; POST /users
    create-user: CreateUserRequest -> User / ValidationError,
    
    ;; PUT /users/{id}
    update-user: UpdateUserRequest -> User / ValidationError / NotFound,
    
    ;; DELETE /users/{id}
    delete-user: UserID -> Success / NotFound
}

ListRequest = {
    ? offset: int .default 0,
    ? limit: int .default 20 .le 100,
    ? sort: "name" / "created" / "email"
}

UserList = {
    users: [* User],
    total: int .ge 0,
    ? next_offset: int
}
```

### Real-time Messaging

```csil
;; WebSocket/streaming API
service ChatService {
    ;; Join a chat room
    join-room: JoinRequest -> JoinResponse / RoomError,
    
    ;; Bidirectional message stream
    messages: Message <-> Message,
    
    ;; Real-time notifications
    notifications: NotificationRequest <-> Notification
}

Message = {
    @send-only
    ? content: text .size (1..1000),
    
    @receive-only
    ? id: text,
    
    @receive-only
    ? timestamp: int,
    
    @receive-only
    ? author: text,
    
    room_id: text
}
```

### Complex Validation

```csil
;; Payment processing with complex validation
PaymentMethod = "card" / "bank" / "paypal" / "crypto"

Payment = {
    amount: int .gt 0,
    currency: text .size (3..3),
    method: PaymentMethod,
    
    @depends-on(method = "card")
    ? card: CardDetails,
    
    @depends-on(method = "bank")
    ? bank: BankDetails,
    
    @depends-on(method = "paypal")  
    ? paypal_email: Email,
    
    @depends-on(method = "crypto")
    ? crypto: CryptoDetails
}

CardDetails = {
    @description("Card number without spaces")
    @min-length(13)
    @max-length(19)
    number: text .regex "^[0-9]+$",
    
    @description("MM/YY format")
    expiry: text .regex "^(0[1-9]|1[0-2])/[0-9]{2}$",
    
    @description("3 or 4 digit CVV")
    cvv: text .regex "^[0-9]{3,4}$",
    
    holder_name: text .size (1..100)
}
```

## Best Practices

### 1. Type Organization

- Define reusable types at the top of files
- Use semantic type names (UserID vs int)
- Group related types together
- Consider creating a `common/types.csil` file for common/universal types

### 2. Constraint Usage

- Apply constraints at the type definition level when possible
- Use `.default` for optional fields with common values
- Combine constraints for complex validation
- Document why constraints exist with `@description`

### 3. Service Design

- Keep operations focused and single-purpose
- Use consistent naming conventions
- Group related operations in the same service
- Design for forward compatibility

### 4. Metadata Best Practices

- Always include `@description` for public APIs
- Use `@receive-only` for server-generated fields like IDs
- Use `@send-only` for client-only input fields
- Document field dependencies with `@depends-on`

### 5. Error Handling

- Define clear error types
- Use choices for multiple possible outcomes
- Include error codes and messages
- Consider versioning error formats

### 6. Modularity

- Split large specifications into multiple files
- Use imports to share common types
- Avoid circular dependencies
- Version your API specifications with Options metadata

### 7. Code Generation

- Test generated code regularly
- Use generator-specific annotations sparingly (describe for posterity, not just one tool)
- Maintain backward compatibility
- Document breaking changes

### 8. Documentation

- Comment complex type definitions
- Explain business logic in descriptions
- Provide examples in comments
- Maintain a changelog

## Future Extensions

Planned features for future CSIL versions:

### Advanced Control Operators

- `.ne` (not equal constraint)
- `.bits` (bit-level constraints)
- `.and` (type intersection)
- `.within` (subset constraints)
- `.json`, `.cbor`, `.cborseq` (encoding specifications)

### Enhanced Service Features

- Service inheritance and composition
- Middleware/interceptor definitions
- Rate limiting annotations
- Authentication/authorization directives
- Service versioning

### Type System Extensions

- Generic types with parameters
- Type aliases with constraints
- Enum types with values
- Discriminated unions
- Recursive type definitions

### Validation Extensions

- Cross-field validation rules
- Custom validation functions
- Context-aware validation

### Generator Improvements

- Incremental generation
- Custom generator plugins
- Template-based generation
- Multi-version support

### Tooling

- Language server protocol (LSP) support
- IDE plugins and extensions
- Interactive documentation
- Migration tools

## Conclusion

CSIL provides a powerful, extensible interface definition language that builds upon CDDL's solid foundation. By adding service definitions, metadata annotations, and enhanced code generation capabilities while maintaining CDDL compatibility, CSIL enables teams to define, validate, and generate type-safe APIs across multiple languages, protocols, and platforms.

The language continues to evolve based on real-world usage and community feedback, with a focus on maintaining backward compatibility while adding powerful new features for modern API development.

## References

- [RFC 8610](https://datatracker.ietf.org/doc/html/rfc8610) - Concise Data Definition Language (CDDL)
- [RFC 7049](https://datatracker.ietf.org/doc/html/rfc7049) - Concise Binary Object Representation (CBOR)
- [CDDL Tool](https://github.com/cbor-wg/cddl) - Reference CDDL implementation
- [CSIL Repository](https://github.com/catalystcommunity/csilgen) - CSIL implementation and tools
