set logging redirect on
set logging enabled on
set startup-with-shell off
set disable-randomization off
set print frame-arguments none
set print thread-events off
set language c
set environment CERASTREAM_READER_DIAGNOSTIC 1
set environment LD_DEBUG libs
starti
info inferiors
set breakpoint pending on
tbreak srt_listen_callback
commands
  silent
  printf "reader-call srt_listen_callback\n"
  continue
end
tbreak srt_listen
commands
  silent
  printf "reader-call srt_listen\n"
  continue
end
continue
if $_isvoid($_exitcode)
  printf "reader-signal %d\n", $_siginfo.si_signo
  printf "reader-pc %p\n", $pc
  info proc mappings
  bt 16
  thread apply all bt 12
  quit 1
end
printf "reader-exit %d\n", $_exitcode
