# `view_image` implementation notes

Summary for the follow-up dedicated attachment refactor.

## The two-line `view_image` row in `cait-chat`

What appears is not two tool rows. It is:

1. The normal collapsed tool row:

   ```text
   ✓ view_image • assets/image.png
   ```

2. A stray image placeholder line emitted by the pre-existing `Part::Image` branch in `crates/cait-chat/src/transcript.rs`:

   ```rust
   Part::Image(image) => {
       ...
       self.history.push(Entry::Text(
           Role::System,
           format!("Image · {}", image.media_type),
       ));
   }
   ```

   which renders as:

   ```text
   Image · image/png
   ```

Why it happens:

- `EventKind::Committed` for the assistant tool-call message creates the `ToolRow`.
- `EventKind::ToolFinished` updates that same row.
- Then the `Role::Tool` message commits with parts `[Part::ToolResult, Part::Image]`.
  - `Part::ToolResult` finds the pending `ToolRow` and updates it.
  - `Part::Image` falls into the existing placeholder branch and adds a separate `Entry::Text`.
- Since `Role::Tool` has no speaker label in the transcript, no `Speaker` / `MessageEnd` grouping wraps it, so it appears as a second plain line.

That `Part::Image` rendering branch existed before this work, but nothing previously produced a `Part::Image`, so it was never exercised. The `view_image` work activated an unfinished UI path.

Possible fix directions:

- Suppress `Part::Image` when it appears in a `Role::Tool` message (the tool result caption already says `[image: path ...]`), or
- Attach the image metadata to the `ToolRow` and render it as part of that row when expanded, handling both live `ToolFinished` results and replayed history consistently, or
- Only render `Part::Image` in user messages if/when human-attached images are supported.

Recommended: the first or second. The image is model-facing payload, not a separate chat utterance.

## Other shim-like choices

### 1. Splitting a tool message into Tool + User in `genai.rs`

This is the biggest adapter shim, though defensible.

`genai` allots images only to user-role content. Its provider adapters either ignore or reject `ContentPart::Binary` inside `ChatRole::Tool`. Since genai's `ToolResponse` has only `content: String` and no image field, the image cannot go inside the tool response.

So the adapter produces:

```text
genai ChatMessage: Role::Tool -> ToolResponse
genai ChatMessage: Role::User -> Binary(image)
```

This is a projection detail rather than a wire hack: stored `Message` stays `Role::Tool` with `Part::ToolResult` + `Part::Image`, and only `genai.rs` reshapes it for the provider. It depends on providers accepting a tool result followed by user content; OpenAI and Gemini expect that, and Anthropic combines consecutive user messages while requiring `tool_result` blocks before images, which matches this ordering.

A zero-shim version would require genai itself to support image content on tool responses or multi-part tool results.

### 2. `Message::answers` moving `output.image` into `Part::Image`

This is a normalizing side effect:

```rust
if let Some(image) = result.output.image.take() {
    images.push(Part::Image(image));
}
```

Why:

- `genai.rs` only reads `ToolResult.text()` when building `ToolResponse`.
- `cait-core` already has top-level `Part::Image`, and compaction/chat/history understand that, not nested `ToolResult.output.image`.
- Taking rather than cloning avoids storing the image bytes twice in JSON/SQLite.

Slightly surprising: `ToolOutput.image` is populated in a `ToolResult`, then removed once the answer message is constructed. After `Message::answers`, the image lives in a `Part::Image`, not in the result output. A cleaner model might make that impossible by type or give `ToolResult` an explicit image part; that would be a larger refactor.

### 3. Defensive nested-image handling in `to_chat_messages`

`to_chat_messages` also checks `Part::ToolResult(result).output.image` in addition to top-level `Part::Image`. That is redundant for messages built through `Message::answers`, but protects against manually constructed messages.

### 4. Base64 serialization for `Image`

`Image.data: Vec<u8>` now serializes as base64 rather than a JSON number array. This is a deliberate wire-format choice, not a hack: a 3 MiB image as a JSON byte array would blow past the server's 16 MiB frame limit on snapshots. There were no existing image payloads in stored sessions, so there is no compatibility issue in practice, though the protocol version was not bumped because the change is additive.

### 5. No vision-capability gate

Unlike maki, `view_image` is not hidden for models without vision support. This is a missing feature rather than a hack: `cait`'s `ModelSpec` has no `supports_vision` field yet.

## Summary

- The genai conversion is a compatibility shim for genai's tool-role limitations, kept isolated in `genai.rs`.
- `Message::answers` does an implicit but reasonable image normalization.
- The `cait-chat` two-line display is a genuine UI bug caused by activating the old `Part::Image` placeholder branch; it should be fixed by folding the image into the tool row or suppressing the placeholder for tool-role images.
