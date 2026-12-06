/*
 * Keeps code only the command-line tool runs away from PID 1's code.
 *
 * The kernel maps a binary's pages in 64 KiB windows ("fault-around") around
 * every page a process touches, so cold code interleaved with PID 1's boot
 * and supervision paths would count toward PID 1's RSS even though it never
 * runs. `graninit import` (and the `paths` helpers only it uses), `check`,
 * `selftest`, `convert-systemd`, `logs`, `wait-online` and the status tables are gathered into .text.cold, placed before .rodata: the
 * change of permissions (RX, R, RX) gives it a PT_LOAD segment, and so a
 * mapping, of its own, and fault-around never crosses a mapping's edge. The
 * `bench` workload and `client::run`, which services do execute, stay in .text.
 *
 * Patterns match v0-mangled names of functions (`_RNv...`) and closures
 * (`_RNCNv...`) *defined in* those modules, in `.text.<name>` sections or, for
 * `#[cold]` functions, `.text.unlikely.<name>` (`8graninit6import` is the module
 * graninit::import). Generic core/alloc code instantiated for their types is
 * deliberately not matched: LLVM merges identical function bodies, so such an
 * instantiation may be the one copy that PID 1's own code calls.
 * Everything else keeps the linker's default layout.
 */
SECTIONS
{
    .text.cold : {
        *(.graninit.cold)
        *(.text*_RNvNtCs*_8graninit6import* .text*_RNCNvNtCs*_8graninit6import* .text*_RNCNCNvNtCs*_8graninit6import*)
        *(.text*_RNvMNtCs*_8graninit6import* .text*_RNvXs?_NtCs*_8graninit6import* .text*_RNCNvMNtCs*_8graninit6import* .text*_RNCNvMs?_NtCs*_8graninit6import*)
        *(.text*_RNvNtCs*_8graninit5tools5check* .text*_RNCNvNtCs*_8graninit5tools5check* .text*_RNCNCNvNtCs*_8graninit5tools5check*)
        *(.text*_RNvNtCs*_8graninit5tools8selftest* .text*_RNCNvNtCs*_8graninit5tools8selftest* .text*_RNCNCNvNtCs*_8graninit5tools8selftest*)
        *(.text*_RNvNtCs*_8graninit5tools15convert_systemd* .text*_RNCNvNtCs*_8graninit5tools15convert_systemd* .text*_RNCNCNvNtCs*_8graninit5tools15convert_systemd*)
        *(.text*_RNvNtCs*_8graninit5tools19render_systemd_gran* .text*_RNCNvNtCs*_8graninit5tools19render_systemd_gran* .text*_RNCNCNvNtCs*_8graninit5tools19render_systemd_gran*)
        *(.text*_RNvNtCs*_8graninit5tools4logs* .text*_RNCNvNtCs*_8graninit5tools4logs* .text*_RNCNCNvNtCs*_8graninit5tools4logs*)
        *(.text*_RNvNtCs*_8graninit5tools14bench_sdnotify* .text*_RNCNvNtCs*_8graninit5tools14bench_sdnotify*)
        *(.text*_RNvNtCs*_8graninit6online* .text*_RNCNvNtCs*_8graninit6online* .text*_RNCNCNvNtCs*_8graninit6online*)
        *(.text*_RNvNtCs*_8graninit6loader11unit_layers* .text*_RNCNvNtCs*_8graninit6loader11unit_layers*)
        *(.text*_RNvNtCs*_8graninit5admin* .text*_RNCNvNtCs*_8graninit5admin* .text*_RNCNCNvNtCs*_8graninit5admin*)
        *(.text*_RNvMNtCs*_8graninit5admin* .text*_RNvMs*_NtCs*_8graninit5admin* .text*_RNCNvMNtCs*_8graninit5admin* .text*_RNCNvMs*_NtCs*_8graninit5admin*)
        *(.text*_RNvNtCs*_8graninit4user* .text*_RNCNvNtCs*_8graninit4user* .text*_RNCNCNvNtCs*_8graninit4user*)
        *(.text*_RNvMNtCs*_8graninit4user* .text*_RNvMs*_NtCs*_8graninit4user* .text*_RNCNvMNtCs*_8graninit4user* .text*_RNCNvMs*_NtCs*_8graninit4user*)
        *(.text*_RNvNtCs*_8graninit5tools10follow_log* .text*_RNCNvNtCs*_8graninit5tools10follow_log* .text*_RNvNtCs*_8graninit5tools8drain_fd* .text*_RNCNvNtCs*_8graninit5tools8drain_fd*)
        *(.text*_RNvNtCs*_8graninit5tools7logs_in* .text*_RNCNvNtCs*_8graninit5tools7logs_in* .text*_RNCNCNvNtCs*_8graninit5tools7logs_in*)
        *(.text*_RNvNtCs*_8graninit8tmpfiles* .text*_RNCNvNtCs*_8graninit8tmpfiles* .text*_RNCNCNvNtCs*_8graninit8tmpfiles*)
        *(.text*_RNvMNtCs*_8graninit8tmpfiles* .text*_RNvMs?_NtCs*_8graninit8tmpfiles* .text*_RNvXs?_NtCs*_8graninit8tmpfiles* .text*_RNCNvMNtCs*_8graninit8tmpfiles* .text*_RNCNvMs?_NtCs*_8graninit8tmpfiles*)
        *(.text*_RNvNtCs*_8graninit10mountlocal* .text*_RNCNvNtCs*_8graninit10mountlocal* .text*_RNCNCNvNtCs*_8graninit10mountlocal*)
        *(.text*_RNvNtCs*_8graninit7storage* .text*_RNCNvNtCs*_8graninit7storage* .text*_RNCNCNvNtCs*_8graninit7storage*)
        *(.text*_RNvMNtCs*_8graninit7storage* .text*_RNvMs?_NtCs*_8graninit7storage* .text*_RNCNvMNtCs*_8graninit7storage* .text*_RNCNvMs?_NtCs*_8graninit7storage*)
        *(.text*_RNvNtCs*_8graninit8sysusers* .text*_RNCNvNtCs*_8graninit8sysusers* .text*_RNCNCNvNtCs*_8graninit8sysusers*)
        *(.text*_RNvMNtCs*_8graninit8sysusers* .text*_RNvMs?_NtCs*_8graninit8sysusers* .text*_RNCNvMNtCs*_8graninit8sysusers* .text*_RNCNvMs?_NtCs*_8graninit8sysusers*)
        *(.text*_RNv*8graninit9dbus_wire* .text*_RNCNv*8graninit9dbus_wire* .text*_RINv*8graninit9dbus_wire*)
        *(.text*_RNv*8graninit11dbus_bridge* .text*_RNCNv*8graninit11dbus_bridge* .text*_RINv*8graninit11dbus_bridge*)
        *(.text*_RNv*8graninit7syslogd* .text*_RNCNv*8graninit7syslogd* .text*_RINv*8graninit7syslogd*)
        *(.text*_RNv*8graninit9systemctl* .text*_RNCNv*8graninit9systemctl* .text*_RINv*8graninit9systemctl*)
        *(.text*_RNvNtCs*_8graninit6logind* .text*_RNCNvNtCs*_8graninit6logind* .text*_RNCNCNvNtCs*_8graninit6logind*)
        *(.text*_RNvMs_NtCs*_8graninit6logindNtB* .text*_RNvMs?_NtCs*_8graninit6logindNtB* .text*_RNCNvMs_NtCs*_8graninit6logind* .text*_RNCNvMs?_NtCs*_8graninit6logindNtB*)
        *(.text*_RNvNtCs*_8graninit5blkid* .text*_RNCNvNtCs*_8graninit5blkid* .text*_RNCNCNvNtCs*_8graninit5blkid*)
        *(.text*_RNvNtCs*_8graninit5tools2ok* .text*_RNCNvNtCs*_8graninit5tools2ok* .text*_RNCNCNvNtCs*_8graninit5tools2ok*)
        *(.text*_RNvNtCs*_8graninit6client6run_in* .text*_RNCNvNtCs*_8graninit6client6run_in* .text*_RNCNCNvNtCs*_8graninit6client6run_in*)
        *(.text*_RNvNtCs*_8graninit6client3run .text*_RNvNtCs*_8graninit6client3ask* .text*_RNvNtCs*_8graninit6client11ask_for_uid* .text*_RNvNtCs*_8graninit6client9ask_inner* .text*_RNvNtCs*_8graninit6client8duration*)
        *(.text*_RNvNtCs*_8graninit6client10power_verb* .text*_RNvNtCs*_8graninit6client8complain* .text*_RNvNtCs*_8graninit6client8basename* .text*_RNvNtCs*_8graninit6client5print*)
        *(.text*_RNvMNtCs*_8graninit6client* .text*_RNvMs?_NtCs*_8graninit6client*)
        *(.text*_RNvNtCs*_8graninit6client12status_table* .text*_RNCNvNtCs*_8graninit6client12status_table* .text*_RNCNCNvNtCs*_8graninit6client12status_table*)
        *(.text*_RNvNtCs*_8graninit6client13analyze_table* .text*_RNCNvNtCs*_8graninit6client13analyze_table* .text*_RNCNCNvNtCs*_8graninit6client13analyze_table*)
        *(.text*_RNvNtCs*_8graninit6client10deps_table* .text*_RNCNvNtCs*_8graninit6client10deps_table* .text*_RNCNCNvNtCs*_8graninit6client10deps_table*)
        *(.text*_RNvNtCs*_8graninit6client21fallback_power_program* .text*_RNCNvNtCs*_8graninit6client21fallback_power_program* .text*_RNCNCNvNtCs*_8graninit6client21fallback_power_program*)
        *(.text*_RNvNtCs*_8graninit6client14fallback_power* .text*_RNCNvNtCs*_8graninit6client14fallback_power* .text*_RNCNCNvNtCs*_8graninit6client14fallback_power*)
        *(.text*_RINvNtNtNtNtCs*_4core5slice4sort*8graninit6client13analyze_table*)
        *(.text*_RNvNtCs*_8graninit5paths8list_dir* .text*_RNCNvNtCs*_8graninit5paths8list_dir*)
        *(.text*_RNvNtCs*_8graninit5paths5under* .text*_RNCNvNtCs*_8graninit5paths5under*)
        *(.text*_RNvNtCs*_8graninit5paths13is_usr_merged* .text*_RNCNvNtCs*_8graninit5paths13is_usr_merged*)
        *(.text*_RNvNtCs*_8graninit5paths19find_device_manager* .text*_RNCNvNtCs*_8graninit5paths19find_device_manager*)
        *(.text*_RNvNtCs*_8graninit5paths9find_dbus* .text*_RNCNvNtCs*_8graninit5paths9find_dbus*)
        *(.text*_RNvNtCs*_8graninit5paths10find_seatd* .text*_RNCNvNtCs*_8graninit5paths10find_seatd*)
        *(.text*_RNvNtCs*_8graninit5paths13find_turnstile* .text*_RNCNvNtCs*_8graninit5paths13find_turnstile*)
        *(.text*_RNvNtCs*_8graninit5paths10find_greetd* .text*_RNCNvNtCs*_8graninit5paths10find_greetd*)
        *(.text*_RNvNtCs*_8graninit5paths12find_elogind* .text*_RNCNvNtCs*_8graninit5paths12find_elogind*)
        /* This module's own generic functions (instantiations of them). */
        *(.text*_RINvNtCs*_8graninit6import4join* .text*_RINvNtCs*_8graninit5tools2ok*)
        /* Jump tables / per-function rodata for cold-only modules. */
        *(.rodata._RNv*8graninit6import* .rodata..Lswitch.table.*8graninit6import*)
        *(.rodata._RNv*8graninit8tmpfiles* .rodata._RNv*8graninit5admin* .rodata._RNv*8graninit4user*)
        *(.rodata._RNv*8graninit5tools* .rodata._RNv*8graninit6online* .rodata._RNv*8graninit10mountlocal* .rodata._RNv*8graninit5blkid*)
        *(.rodata._RNv*8graninit7storage* .rodata._RNv*8graninit8sysusers* .rodata._RNv*8graninit9dbus_wire* .rodata._RNv*8graninit11dbus_bridge* .rodata._RNv*8graninit7syslogd* .rodata._RNv*8graninit9systemctl* .rodata._RNv*8graninit6logind*)
        /* .rodata then starts on a page of its own. */
        . = ALIGN(4096);
    }
}
INSERT BEFORE .rodata;

/* PID 1's code then starts on a page of its own too: no page holds the end of
   .rodata and the start of .text, so neither costs PID 1 an extra page.
   Inside .text, hot boot/supervision code and mem* primitives are packed at
   the front while optional features, shutdown, panic, and .text.unlikely.*
   paths stay at the tail so kernel fault-around loads minimal cold code. */
SECTIONS
{
    .rodata.end_pad : { . = ALIGN(4096); }
    .text : {
        *(.text.start)
        *(.text.mem* .text.strlen)
        *(.text._RNvCs*_8graninit5entry* .text._RNvCs*_8graninit7c_bytes*)
        *(.text._RNv*8graninit4init* .text._RNCNv*8graninit4init*)
        *(.text._RNv*8graninit4boot* .text._RNCNv*8graninit4boot*)
        *(.text._RNv*8graninit6config* .text._RNCNv*8graninit6config*)
        *(.text._RNv*8graninit6loader* .text._RNCNv*8graninit6loader*)
        *(.text._RNv*8graninit7manager* .text._RNCNv*8graninit7manager*)
        *(.text._RNv*8graninit9supervise* .text._RNCNv*8graninit9supervise*)
        *(.text._RNv*8graninit4exec* .text._RNCNv*8graninit4exec*)
        *(.text._RNv*8graninit3ctl* .text._RNCNv*8graninit3ctl*)
        *(.text._RNv*8graninit3sys* .text._RNCNv*8graninit3sys*)
        *(.text._RNv*8graninit4unit* .text._RNCNv*8graninit4unit*)
        *(.text._RNv*8graninit4time* .text._RNCNv*8graninit4time*)
        *(.text._RNv*8graninit3fmt* .text._RNCNv*8graninit3fmt*)
        *(.text._RNv*8graninit4heap* .text._RNCNv*8graninit4heap*)
        *(.text._RNv*8graninit5paths* .text._RNCNv*8graninit5paths*)
        *(.text._R*4core* .text._R*5alloc* .text._R*17compiler_builtins*)
        *(.text._R*)
        *(.text.unlikely*)
        *(.text .text.*)
    }
}
INSERT AFTER .rodata;
