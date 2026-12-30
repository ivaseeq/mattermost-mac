# Using Postroom

This guide covers the development preview. Available actions depend on your
server, permissions and platform. See the [runtime checks](runtime-verification.md)
for the combinations tested so far.

## Find a conversation and return to it

On macOS press **⌘K** and choose a channel or direct message. Open a thread
to see replies beside the channel in a wide window. When both editors are
visible, **F6** moves between them. Check the destination beside the send
button before sending. Each editor keeps its own text and attachments.

Use **⌘[** and **⌘]** on macOS to go back and forward through recent visits.
On other platforms use **Alt+Left** and **Alt+Right** outside text fields.
Postroom checks access again when you return. An older position can be
restored when its message is still in the loaded history.

To read a long post, choose **More → Read full message**. Select and copy
text, scroll with **Page Up** and **Page Down**, and press **Escape** to
return to the conversation.

## Search messages and files

1. Open **Search → Messages** and enter a query. Under **Filters**, use
   an author's username, a local calendar date such as `2026-03-14`, or both.
   Dates follow your computer's time zone.
2. To narrow the loaded pages to the open channel, select **Limit to channel**.
   More matches may appear as you load further pages.
3. Choose **Open original**. Use **Back to search results** to return to the
   query and the selected result.

Use **Search → Files** to look for a file by name. **Open file message**
takes you to the post that owns the attachment. When two files have the same
name, check the channel and message date.

**Files → This channel** lists attachments from one page of conversation
history at a time. An empty page can still have older posts. Use **Older
posts** to continue or **Latest posts** to return to the newest page. If
an entire page shares one timestamp, the server's time cursor may skip
other posts at that instant. Postroom warns before you continue.

## Send and save with confidence

- If delivery is uncertain, choose **Check delivery** (**Check** in a
  narrow window) before composing another copy. Postroom checks for the
  original message on the server. You can keep editing a new draft.
- In a read-only channel or thread you can still edit the local draft.
  Choose **Recheck** after permissions change.
- **Cancel upload** stops the remaining files in that batch. Files already
  attached to the draft stay there until you remove them.
- To share a link between eligible public channels on the same team, choose
  **More → Forward message link**, select the destination, then **Open
  editor with link**. Review the link and add a comment before choosing
  **Send**. Choose an empty destination editor to keep an existing draft.
- Open an image preview and use **Left** and **Right** to move between
  images. Supported animated GIFs start paused. Choose **Play** for one
  pass. **Save file** checks that the attachment still belongs to the
  original message. If the conversation changes during the check, return
  to the post and choose **Save file** again.

## Organize your workspace

Open **Workspace → Channel categories** to create a personal group,
change its position or move the current channel. Some group changes are
unavailable when they could also affect favorites or notification settings.
A favorite that also belongs to a personal category appears once in the
channel list. Use **Workspace → Channel info** to check notification
settings and edit the channel header or description where permitted.

Under **Workspace → Availability**, choose a state and select **Apply**.
To display a short note, open **Custom status**, enter the text and choose
an expiry. Arrow keys move through the times, **Enter** selects a time and
**Escape** keeps the previous choice. **Save** publishes the status.

Open **Workspace → Appearance** to change language, message size, spacing
or colors. **Increase contrast** and **Reduce motion** work independently.
You can also open **Keyboard shortcuts** from this panel.
