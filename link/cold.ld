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
        *(.text*_RNvMs*_NtCs*_8graninit8tmpfiles* .text*_RNvXs*_NtCs*_8graninit8tmpfiles*)
        *(.text*_RNvNtCs*_8graninit10mountlocal* .text*_RNCNvNtCs*_8graninit10mountlocal* .text*_RNCNCNvNtCs*_8graninit10mountlocal*)
        *(.text*_RNvNtCs*_8graninit6blkid* .text*_RNCNvNtCs*_8graninit6blkid* .text*_RNCNCNvNtCs*_8graninit6blkid*)
        *(.text*_RNvNtCs*_8graninit5tools2ok* .text*_RNCNvNtCs*_8graninit5tools2ok* .text*_RNCNCNvNtCs*_8graninit5tools2ok*)
        *(.text*_RNvNtCs*_8graninit6client12status_table* .text*_RNCNvNtCs*_8graninit6client12status_table* .text*_RNCNCNvNtCs*_8graninit6client12status_table*)
        *(.text*_RNvNtCs*_8graninit6client13analyze_table* .text*_RNCNvNtCs*_8graninit6client13analyze_table* .text*_RNCNCNvNtCs*_8graninit6client13analyze_table*)
        *(.text*_RNvNtCs*_8graninit6client10deps_table* .text*_RNCNvNtCs*_8graninit6client10deps_table* .text*_RNCNCNvNtCs*_8graninit6client10deps_table*)
        *(.text*_RNvNtCs*_8graninit6client21fallback_power_program* .text*_RNCNvNtCs*_8graninit6client21fallback_power_program* .text*_RNCNCNvNtCs*_8graninit6client21fallback_power_program*)
        *(.text*_RNvNtCs*_8graninit6client14fallback_power* .text*_RNCNvNtCs*_8graninit6client14fallback_power* .text*_RNCNCNvNtCs*_8graninit6client14fallback_power*)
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
        /* .rodata then starts on a page of its own. */
        . = ALIGN(4096);
    }
}
INSERT BEFORE .rodata;

/* PID 1's code then starts on a page of its own too: no page holds the end of
   .rodata and the start of .text, so neither costs PID 1 an extra page. */
SECTIONS
{
    .rodata.end_pad : { . = ALIGN(4096); }
}
INSERT AFTER .rodata;
