# TODO

- let the creator pick the room name when creating a room (instead of a random one)
- make the "Copy invite link" button less shit
- server remembers chat history
- folder upload: the browser zips the folder (keeping its structure) and uploads it as one .zip (drag & drop a folder, plus a "pick folder" option)
- uploaded files: automatic cleanup of old files and a limit on total disk space used
- speed limits (per client and server-wide) for all network traffic, implemented in our server
- fix ugly startup message "listening on http://0.0.0.0:8080 (max upload 100 MiB)"
- security: client solves hashes (proof of work) before joining/sending/uploading
- implement our own STUN server
- implement our own TURN server (fallback for screen sharing when direct connections fail)
- screen audio sharing (system audio where supported, no voice processing, tell the user when there's no sound)
