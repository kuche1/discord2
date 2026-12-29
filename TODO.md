# TODO

- uploaded files: automatic cleanup of old files and a limit on total disk space used
- speed limits (per client and server-wide) for all network traffic, implemented in our server
- fix ugly startup message "listening on http://0.0.0.0:8080 (max upload 100 MiB)"
- security: client solves hashes (proof of work) before joining/sending/uploading
- implement our own STUN server
- implement our own TURN server (fallback for screen sharing when direct connections fail)
- screen audio sharing (system audio where supported, no voice processing, tell the user when there's no sound)
- spam rate limit (max messages per client per time)
- files are attached first and only sent when pressing send (instead of uploading immediately)
