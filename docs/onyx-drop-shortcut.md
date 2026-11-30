# The Onyx Drop shortcut

Onyx Drop needs one shortcut, built once in the iPhone's Shortcuts app and
then shared as an iCloud link. iPhones only add shortcuts from such links
(a shortcut file made on a PC is refused), so it has to be made on an
iPhone. Once the link is in `islet_core::onyx_drop::SHORTCUT_LINK`, Settings
shows it as a QR code and nobody else builds anything.

## What it does

- **Shared to** (Share → Onyx Drop on photos, videos or files): sends each
  one to the PC.
- **Run on its own** (from the Shortcuts app or a Home Screen icon): a menu
  with *Get files from PC* and *Pair with a PC*.
- **First run:** no saved PC yet, so it scans the pairing code in
  Settings › Onyx Drop and saves it in `Shortcuts/OnyxDrop.txt`
  (iCloud Drive).

The pairing code is a URL, `http://<pc address>:47821/<key>/`; every request
adds to the end of it:

| Request | Does |
|---|---|
| `POST <base>send?name=<URL-encoded name>`, body = the file | Saves it in Downloads › Onyx Drop. A name with no extension gets one from the file's bytes. |
| `GET <base>inbox` | `{"files":[{"id":"1","name":"a.pdf","size":10,"kind":"file"}]}`; `kind` is `photo`, `video` or `file`. |
| `GET <base>file/<id>` | The file, with its name; it leaves the inbox once sent. |

## Building it

In Shortcuts, tap **+**. Name it **Onyx Drop**. In the shortcut's details (ⓘ):
turn on **Show in Share Sheet**, set it to receive **Images, Media, Files and
PDFs**, and set **If there's no input** to **Continue**.

Then add these actions, in order. Variables in [brackets] are picked from the
variable bar above the keyboard.

1. **Get File from Folder**: folder **Shortcuts**, path `OnyxDrop.txt`,
   **Error If Not Found** off.
2. **If** [File] **does not have any value**
   1. **Scan QR or Barcode**
   2. **Save File**: [QR/Barcode], **Ask Where to Save** off, destination
      path `OnyxDrop.txt` in Shortcuts, **Overwrite If File Exists** on.
3. **End If**
4. **Get File from Folder**: Shortcuts, `OnyxDrop.txt`.
5. **Get Text from Input**: [File]. Then **Set Variable** `Base` to [Text].
6. **If** [Shortcut Input] **has any value**: sending to the PC.
   1. **Repeat with Each** item in [Shortcut Input]
      1. **Get Name** of [Repeat Item].
      2. **URL Encode** [Name].
      3. **Get Contents of URL**: `[Base]send?name=[URL Encoded Text]`,
         method **POST**, Request Body **File**, file [Repeat Item].
   2. **End Repeat**
   3. **Show Notification**: `Sent to your PC`.
7. **Otherwise**: nothing shared, so the menu.
   1. **Choose from Menu** with **Get files from PC** and **Pair with a PC**.
   2. Under **Get files from PC**:
      1. **Get Contents of URL**: `[Base]inbox`.
      2. **Get Dictionary Value** `files` from [Contents of URL].
      3. **Count** Items in [Dictionary Value].
      4. **If** [Count] **is** `0`: **Show Notification**
         `Nothing waiting on your PC`, then **Stop This Shortcut**.
         **End If**.
      5. **Repeat with Each** item in [Dictionary Value]
         1. **Get Dictionary Value** `id` from [Repeat Item].
         2. **Get Contents of URL**: `[Base]file/[Dictionary Value]`.
         3. **Get Dictionary Value** `kind` from [Repeat Item].
         4. **If** [Dictionary Value] **is** `file`: **Save File**
            [Contents of URL], **Ask Where to Save** off, destination
            `Onyx Drop/` in Shortcuts.
            **Otherwise**: **Save to Photo Album** [Contents of URL],
            album **Recents**. **End If**.
      6. **End Repeat**, then **Show Notification** `Saved [Count] from your PC`.
   3. Under **Pair with a PC**:
      1. **Scan QR or Barcode**.
      2. **Save File** [QR/Barcode] to `OnyxDrop.txt` in Shortcuts,
         **Ask Where to Save** off, **Overwrite If File Exists** on.
      3. **Show Notification** `Paired`.
   4. **End Menu**
8. **End If**

The first time it reaches the PC, iOS asks to let Shortcuts find devices on
the local network: allow it.

## Sharing it

Tap the shortcut's **Share** (or long-press it → Share) → **Copy iCloud
Link**. Put that link in `SHORTCUT_LINK` in
`crates/islet-core/src/onyx_drop.rs`. Settings then shows it as the
"Add the shortcut" QR code. A changed shortcut needs a fresh link.

## When it stops working

- **The PC's address changed** (a new router, or the router gave it a new
  one): run Onyx Drop, choose **Pair with a PC**, and scan the code again.
  Reserving the PC's address in the router stops this.
- **"Not paired with this PC":** someone pressed *New pairing code* in
  Settings. Pair again.
- **Can't connect:** check that the phone and PC are on the same Wi-Fi,
  Onyx Drop is on, and Windows Firewall allows Onyx on private networks.
