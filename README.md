# An incredibly simple drawing canvas

## keybinds
| Keybind | Action |
| :--- | :--- |
| `z` | Undo |
| `shift` + `z` | Redo |
| `e` | Erase strokes |
| `i` | Invert contrast |
| `r` | Show or hide the A4 rulers and page ticks |
| `shift` | Hold to draw straight line |
| `space` | Hold space to pan around |
| `h j k l` | Use vim keybinds to jump by 85% of the screen |
| `shift` + `h j k l` | Use vim binds to jump by 10% of the screen |
| `f` | Toggle document overview, clicking on a particular location while in overview mode will take you straight to that location |
| `:` | Open command menu |
| `s` | Toggle selection mode |
| `Esc` | Leave selection or space insertion mode |
| `g` | Insert a page with rulers on, or toggle bounded space insertion with rulers off |
| `y` | Copy selected strokes |
| `x` | Cut selected strokes |
| `p` | Paste clipboard strokes at the pointer in selection mode |
| `d` | Delete selected strokes |
| Arrow keys | Move selected strokes by one pixel per press |
| `1`–`9` | Set the brush color, or recolor the selected strokes in selection mode |

In selection mode, click to select the topmost stroke or drag to select strokes fully inside the rectangle. Drag inside the selection box to move the group. The outline follows the pointer, and the strokes move on release. Space-drag and middle-button drag still pan. The in-app clipboard stays available when you leave selection mode. Move, cut, paste, delete, and recolor are each one undo step.

With rulers on, press `g` to insert a blank page before the page under the pointer. Strokes between the rulers from that page onward move down one page. A stroke crossing the cut or either side blocks the insertion. Use `z` to undo. Turning on the rulers exits space insertion mode.

In space insertion mode, point at a gap between strokes, drag the guide down, and release. Only strokes below the guide within the displayed span move. Drag either end handle to change the span. Its edges stay fixed on the canvas when you pan and are remembered for the next use. The guide turns red if a stroke straddles the cut or either side of the affected area. An insertion is one undo step.

Press `r` to toggle the rulers at canvas coordinates X = 0 and X = 1,600.
Short inward ticks start at Y = 0 and repeat every 2,332.63 canvas units in
both directions, matching A4 with 10 mm margins. The rulers stay aligned
with your writing across pans, resizes and document reopens. If both are
outside the viewport, pan horizontally to bring one into view.

Rulers start hidden and are hidden in overview. They require no saved
settings and do not change the document or automatic PDF pagination.
