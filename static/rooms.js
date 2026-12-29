"use strict";

// The "Change room" and "Create room" popups in the room page's header.
//
// Each popup gets its own history entry ("#join", "#create"), so the
// browser's back button closes it. Going to another room replaces that
// entry, so "back" from the new room returns to the previous one.

(() => {
  const $ = (id) => document.getElementById(id);
  const ROOM_NAME = /^[A-Za-z0-9_-]{1,64}$/;
  const currentRoom = decodeURIComponent(location.pathname.split("/")[2] || "");

  function randomRoomName() {
    const bytes = crypto.getRandomValues(new Uint8Array(6));
    return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
  }

  // Accepts a full invite link (".../r/name") or just the room name.
  function parseRoom(text) {
    const match = text.trim().match(/^(?:.*\/r\/)?([A-Za-z0-9_-]{1,64})\/?(?:[?#].*)?$/);
    return match ? match[1] : null;
  }

  const popups = {
    "#create": {
      dialog: $("create-dialog"),
      onOpen() {
        $("create-error").hidden = true;
        const input = $("create-input");
        input.value = randomRoomName();
        setTimeout(() => input.select()); // type to replace the suggestion
      },
      roomFrom() {
        const name = $("create-input").value.trim();
        if (ROOM_NAME.test(name)) return name;
        $("create-error").hidden = false;
        return null;
      },
    },
    "#join": {
      dialog: $("join-dialog"),
      onOpen() {
        $("join-error").hidden = true;
        const input = $("join-input");
        input.value = "";
        setTimeout(() => input.focus());
      },
      roomFrom() {
        const name = parseRoom($("join-input").value);
        if (name) return name;
        $("join-error").hidden = false;
        return null;
      },
    },
  };

  let leavingPage = false;

  function openPopup(hash) {
    const popup = popups[hash];
    if (popup.dialog.open) return;
    popup.onOpen();
    popup.dialog.showModal();
  }

  function closeOtherPopups(keepHash) {
    for (const [hash, popup] of Object.entries(popups)) {
      if (hash !== keepHash && popup.dialog.open) popup.dialog.close();
    }
  }

  $("create-room").onclick = () => {
    history.pushState(null, "", "#create");
    openPopup("#create");
  };
  $("change-room").onclick = () => {
    history.pushState(null, "", "#join");
    openPopup("#join");
  };

  // Back/forward buttons.
  window.addEventListener("popstate", () => {
    closeOtherPopups(location.hash);
    if (popups[location.hash]) openPopup(location.hash);
  });

  for (const [hash, popup] of Object.entries(popups)) {
    // Closed some other way (Escape, Cancel): drop its history entry too.
    popup.dialog.onclose = () => {
      if (location.hash === hash && !leavingPage) history.back();
    };
    popup.dialog.querySelector(".cancel").onclick = () => popup.dialog.close();

    popup.dialog.querySelector("form").onsubmit = (e) => {
      e.preventDefault();
      const room = popup.roomFrom();
      if (!room) return;
      if (room === currentRoom) {
        popup.dialog.close(); // already here
        return;
      }
      leavingPage = true;
      location.replace("/r/" + encodeURIComponent(room));
    };
  }

  // Opened directly at ".../r/name#join" or "#create": put the room
  // underneath the popup in the history.
  if (popups[location.hash]) {
    const hash = location.hash;
    history.replaceState(null, "", location.pathname);
    history.pushState(null, "", hash);
    openPopup(hash);
  }
})();
