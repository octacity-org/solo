# Markdown

`<markdown>` draws GitHub-flavoured Markdown natively, with text that can be
selected and copied across blocks. It does not scroll by itself: put it in a
`View` that does.

```tsx
import type { MarkdownController, MarkdownTaskToggle } from "@solo/solid"

function Reader(props: { folder: string }) {
  let document!: MarkdownController
  const [source, setSource] = createSignal(text)

  return (
    <View style={{ flexGrow: 1, minHeight: 0, overflowY: "scroll" }}>
      <markdown
        ref={(controller) => (document = controller)}
        source={source()}
        baseDir={props.folder}
        onLinkClick={(event) => {
          if (!event.value!.startsWith("#")) openExternalUrl(event.value!)
        }}
        onTaskToggle={(event) => {
          const { position, checked } = event.data as MarkdownTaskToggle
          const mark = checked ? "x" : " "
          setSource((s) => s.slice(0, position + 1) + mark + s.slice(position + 2))
        }}
      />
    </View>
  )
}
```

## Images

Set `baseDir` to the document's folder to draw images from files: relative
paths, absolute paths and `file://` URLs. Each is drawn on a line of its own,
at its own size or as wide as the text. One that cannot be loaded shows its
alternative text.

Solo does not download images. One on the web, and any image without
`baseDir`, is a link with the alternative text.

`baseDir` is where relative paths start, not a limit: a document can name any
file the app can read.

## Headings and links

`onLinkClick` gives the clicked URL as `event.value`. Clicking a link to a
heading, such as `[Install](#install)`, also scrolls the nearest scrolling
ancestor to it. Headings have the names GitHub gives them.

`headings()` lists them as `{ id, level, text, y }`, for a table of contents.
`y` is in pixels from the top of the document, or `null` before it is first
drawn. `scrollToHeading(id)` scrolls to one in the next frame, and returns
whether it exists.

## Tasks

`- [ ]` and `- [x]` are drawn as checkboxes. With `onTaskToggle` they can be
clicked: `event.data` holds the `position` of the marker's `[` in `source`, in
UTF-16 code units, and the `checked` state the click asks for. Solo does not
change `source`; the app does.

## Footnotes and HTML

A footnote reference is a numbered link to its footnote. Footnotes are listed
at the end.

HTML is reduced to what Markdown can show; this is not an HTML renderer.
Headings, paragraphs, line breaks, rules, lists, `<pre>`, links, images, bold,
italic, code and strikethrough are applied. Every other tag is dropped and its
text kept, so `<details>` is always open, and attributes such as `align` have
no effect. Comments, `<script>` and `<style>` are not shown.

## Long documents

In a document of more than 64 blocks and list items, only those in view are
built. Every block is measured once, so the scroll height is exact, and an
edit measures only the blocks it changed. Opening a document, or changing its
width, measures all of it: about 0.2 s for 180 KB on a recent Mac.

- One very long code block or table is a single block, and is built whole.
- Automation's `getPaintedText` lists only the blocks that were built.
- A wide table that leaves the view may lose its horizontal scroll position.
