"use strict";

// A minimal ZIP writer for folder uploads. Files are stored uncompressed
// (method 0): simple and fast, and most large files (images, video,
// archives) are compressed already. File contents are never held in memory
// all at once: each file is streamed once to compute its checksum, and the
// final Blob just points at the original files.
//
// Limits of the plain ZIP format (no ZIP64): fewer than 65535 entries and
// under 4 GiB in total.

const ZIP_MAX_ENTRIES = 0xffff;
const ZIP_MAX_BYTES = 0xffffffff;

const CRC_TABLE = (() => {
  const table = new Uint32Array(256);
  for (let n = 0; n < 256; n++) {
    let c = n;
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    table[n] = c >>> 0;
  }
  return table;
})();

async function crc32OfBlob(blob) {
  let crc = 0xffffffff;
  const reader = blob.stream().getReader();
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    for (let i = 0; i < value.length; i++) crc = CRC_TABLE[(crc ^ value[i]) & 0xff] ^ (crc >>> 8);
  }
  return (crc ^ 0xffffffff) >>> 0;
}

/** Date and time in the old MS-DOS format ZIP uses. */
function dosDateTime(ms) {
  const d = new Date(ms);
  const year = Math.max(1980, d.getFullYear());
  return {
    time: (d.getHours() << 11) | (d.getMinutes() << 5) | (d.getSeconds() >> 1),
    date: ((year - 1980) << 9) | ((d.getMonth() + 1) << 5) | d.getDate(),
  };
}

/**
 * Builds a ZIP file. `entries` is a list of { path, file } for files and
 * { path } for (empty) folders; paths use "/" and folders end with "/".
 * `onProgress(doneBytes, totalBytes)` is called while checksums are computed.
 */
async function buildZip(entries, onProgress = () => {}) {
  if (entries.length >= ZIP_MAX_ENTRIES) throw new Error(`too many files (${entries.length})`);
  const encoder = new TextEncoder();
  const totalBytes = entries.reduce((sum, e) => sum + (e.file ? e.file.size : 0), 0);

  const parts = [];   // local headers and file contents, in order
  const central = []; // central directory records
  let offset = 0;
  let doneBytes = 0;

  for (const entry of entries) {
    const name = encoder.encode(entry.path);
    const isDir = !entry.file;
    const size = isDir ? 0 : entry.file.size;
    const crc = isDir ? 0 : await crc32OfBlob(entry.file);
    const { time, date } = dosDateTime(isDir ? Date.now() : entry.file.lastModified);
    if (offset + size + 30 + name.length > ZIP_MAX_BYTES) throw new Error("the folder is larger than 4 GiB");

    const local = new DataView(new ArrayBuffer(30));
    local.setUint32(0, 0x04034b50, true); // local file header
    local.setUint16(4, 20, true);         // version needed
    local.setUint16(6, 0x0800, true);     // flags: names are UTF-8
    local.setUint16(8, 0, true);          // method: stored
    local.setUint16(10, time, true);
    local.setUint16(12, date, true);
    local.setUint32(14, crc, true);
    local.setUint32(18, size, true);      // compressed size
    local.setUint32(22, size, true);      // uncompressed size
    local.setUint16(26, name.length, true);
    local.setUint16(28, 0, true);         // extra field length
    parts.push(local.buffer, name);
    if (!isDir) parts.push(entry.file);

    const record = new DataView(new ArrayBuffer(46));
    record.setUint32(0, 0x02014b50, true); // central directory header
    record.setUint16(4, 20, true);         // version made by
    record.setUint16(6, 20, true);         // version needed
    record.setUint16(8, 0x0800, true);
    record.setUint16(10, 0, true);
    record.setUint16(12, time, true);
    record.setUint16(14, date, true);
    record.setUint32(16, crc, true);
    record.setUint32(20, size, true);
    record.setUint32(24, size, true);
    record.setUint16(28, name.length, true);
    record.setUint16(30, 0, true);          // extra field length
    record.setUint16(32, 0, true);          // comment length
    record.setUint16(34, 0, true);          // disk number
    record.setUint16(36, 0, true);          // internal attributes
    record.setUint32(38, isDir ? 0x10 : 0, true); // external attributes: MS-DOS folder flag
    record.setUint32(42, offset, true);     // where the local header starts
    central.push(record.buffer, name);

    offset += 30 + name.length + size;
    doneBytes += size;
    onProgress(doneBytes, totalBytes);
  }

  const centralSize = central.reduce((sum, part) => sum + part.byteLength, 0);
  const end = new DataView(new ArrayBuffer(22));
  end.setUint32(0, 0x06054b50, true); // end of central directory
  end.setUint16(4, 0, true);
  end.setUint16(6, 0, true);
  end.setUint16(8, entries.length, true);
  end.setUint16(10, entries.length, true);
  end.setUint32(12, centralSize, true);
  end.setUint32(16, offset, true);
  end.setUint16(20, 0, true);

  return new Blob([...parts, ...central, end.buffer], { type: "application/zip" });
}

/** Lists everything inside a dropped folder as zip entries, recursively. */
async function entriesFromDirectory(dirEntry) {
  const result = [];
  async function walk(dir) {
    const children = [];
    const reader = dir.createReader();
    // readEntries returns results in batches until it returns an empty one.
    for (;;) {
      const batch = await new Promise((resolve, reject) => reader.readEntries(resolve, reject));
      if (batch.length === 0) break;
      children.push(...batch);
    }
    const path = dir.fullPath.replace(/^\//, "") + "/";
    if (children.length === 0) result.push({ path }); // keep empty folders
    for (const child of children) {
      if (child.isDirectory) {
        await walk(child);
      } else {
        const file = await new Promise((resolve, reject) => child.file(resolve, reject));
        result.push({ path: child.fullPath.replace(/^\//, ""), file });
      }
    }
  }
  await walk(dirEntry);
  return result;
}

/** Zip entries for files picked with <input webkitdirectory>. */
function entriesFromPickedFolder(files) {
  return Array.from(files, (file) => ({ path: file.webkitRelativePath || file.name, file }));
}
