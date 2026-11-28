/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://www.w3.org/TR/media-source-2/#sourcebufferlist

[Exposed=Window, Pref="dom_media_source_enabled"]
interface SourceBufferList : EventTarget {
  readonly attribute unsigned long length;
  getter SourceBuffer (unsigned long index);
  attribute EventHandler onaddsourcebuffer;
  attribute EventHandler onremovesourcebuffer;
};
