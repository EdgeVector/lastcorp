# What's new in LastCorp for the Mac

These notes ship inside the app. **What's new** in the menu bar item shows them: the notes of
an update that is ready, else the notes of the version that runs. Write for the owner of a
company, one line for each thing they can see. The top section is the version in
`src-tauri/tauri.conf.json`; the desktop workflow checks that.

## 0.8.5

- Add photos to a conversation by choosing a file, pasting from the clipboard, or dragging a photo into the window, and see photos right inside messages.
- The window waits to reload while a photo is attached and not yet sent.

## 0.8.4

- After LastCorp is updated, the window shows the new version by itself once you are not at it. You no longer have to quit and open it again.
- The window keeps what you are writing: it waits until your text is sent or cleared.

## 0.8.3

- Settings… is in the LastCorp menu at the top of the screen, and Command-comma opens it.
- AI Settings opens inside the LastCorp window, in its own style (with LastCorp 0.23.1 or newer), and what you were writing stays.

## 0.8.2

- Download asks where to save the file. LastCorp no longer needs access to your Downloads folder, so you can turn that off in System Settings.
- When a file cannot be saved, the window says why.
- On a busy Mac, LastCorp waits for a company that already runs instead of saying that setup did not finish.

## 0.8.1

- Download, beside a file from your employees, saves the file to your Downloads folder and shows it in Finder. Before, it did not save the file.

## 0.8.0

- LastCorp can now perform an explicitly visible, short screen-control action itself, so macOS attributes Accessibility access to the signed LastCorp app and its icon.
- LastCorp restarts itself when an update is ready. It waits until you are not at its window, starts again behind your other apps, and leaves a window that you closed closed.
- While you are at the window, the update waits. Restart to update in the menu bar item still installs it at once.

## 0.7.0

- The page takes the look of LastCorp for iPhone (with LastCorp 0.18.0 or newer): a dark sidebar that runs to the top of the window, an avatar and a status line for each employee, and a bar that shows how many are working.
- Move the window by the top of the sidebar or by the top of a conversation.

## 0.6.0

- Sign in with Claude, Google (Antigravity) or Grok as well as ChatGPT, on the first start. The page offers them when your LastCorp can work with them (0.14.0 or newer). Grok works only after you give your employees full access to this Mac.

## 0.5.0

- Sign in with ChatGPT, on the first start. Your employees do their work with your ChatGPT plan, and LastCorp now installs what that needs and opens the sign-in page for you.

## 0.4.0

- A new Mac needs nothing installed first. LastCorp fetches the tool its parts are built with (Bun) and asks Apple's installer for the developer tools when they are missing.
- LastCorp installs the helper that runs the AI for your employees, and keeps it on the same version as LastCorp.

## 0.3.1

- Restart to update looks for a newer build first, so one restart always ends on the newest LastCorp.
- LastCorp looks for updates every hour.

## 0.3.0

- What's new, in the menu bar item, shows these notes. When an update is ready, it shows what the update brings.
- Skip this update leaves one update out. The next one is offered again.
- Update automatically, in the menu bar item, turns updates off and on.

## 0.2.0

- LastCorp keeps itself up to date. A newer build installs when you quit, or at once with Restart to update in the menu bar item.

## 0.1.0

- LastCorp in its own window. On a Mac without LastDB it installs LastDB first.
- A menu bar item shows how many employees are working, and opens the window or the inbox.
- The Dock icon shows unread mail, and new mail sends a notification.
- Closing the window keeps LastCorp in the menu bar. Quit ends it.
