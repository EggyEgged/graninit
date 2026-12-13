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
        *(.text*_RNvNtCs*_8graninit5tools5check* .text*_RNCNvNtCs*_8graninit5tools5check* .text*_RNCNCNvNtCs*_8graninit5tools5check*)
        *(.text*_RNvNtCs*_8graninit5tools4logs* .text*_RNCNvNtCs*_8graninit5tools4logs* .text*_RNCNCNvNtCs*_8graninit5tools4logs*)
        *(.text*_RNvNtCs*_8graninit5tools14bench_sdnotify* .text*_RNCNvNtCs*_8graninit5tools14bench_sdnotify*)
        *(.text*_RNvNtCs*_8graninit5tools10follow_log* .text*_RNCNvNtCs*_8graninit5tools10follow_log* .text*_RNvNtCs*_8graninit5tools8drain_fd* .text*_RNCNvNtCs*_8graninit5tools8drain_fd*)
        *(.text*_RNvNtCs*_8graninit5tools7logs_in* .text*_RNCNvNtCs*_8graninit5tools7logs_in* .text*_RNCNCNvNtCs*_8graninit5tools7logs_in*)
        *(.text*_RNvNtCs*_8graninit6client6run_in* .text*_RNCNvNtCs*_8graninit6client6run_in* .text*_RNCNCNvNtCs*_8graninit6client6run_in*)
        *(.text*_RNvNtCs*_8graninit6client3run .text*_RNvNtCs*_8graninit6client3ask* .text*_RNvNtCs*_8graninit6client8duration*)
        *(.text*_RNvNtCs*_8graninit6client10power_verb* .text*_RNvNtCs*_8graninit6client8complain* .text*_RNvNtCs*_8graninit6client8basename* .text*_RNvNtCs*_8graninit6client5print*)
        *(.text*_RNvMNtCs*_8graninit6client* .text*_RNvMs?_NtCs*_8graninit6client*)
        *(.text*_RNvNtCs*_8graninit6client12status_table* .text*_RNCNvNtCs*_8graninit6client12status_table* .text*_RNCNCNvNtCs*_8graninit6client12status_table*)
        *(.text*_RNvNtCs*_8graninit6client13analyze_table* .text*_RNCNvNtCs*_8graninit6client13analyze_table* .text*_RNCNCNvNtCs*_8graninit6client13analyze_table*)
        *(.text*_RNvNtCs*_8graninit6client10deps_table* .text*_RNCNvNtCs*_8graninit6client10deps_table* .text*_RNCNCNvNtCs*_8graninit6client10deps_table*)
        *(.text*_RNvNtCs*_8graninit6client21fallback_power_program* .text*_RNCNvNtCs*_8graninit6client21fallback_power_program* .text*_RNCNCNvNtCs*_8graninit6client21fallback_power_program*)
        *(.text*_RNvNtCs*_8graninit6client14fallback_power* .text*_RNCNvNtCs*_8graninit6client14fallback_power* .text*_RNCNCNvNtCs*_8graninit6client14fallback_power*)
        *(.text*_RINvNtNtNtNtCs*_4core5slice4sort*8graninit6client13analyze_table*)
        /* Jump tables / per-function rodata for cold-only modules. */
        *(.rodata._RNv*8graninit5tools*)
        /* .rodata.rare then starts on a page of its own. */
        . = ALIGN(4096);
    }
    /* Read-only barrier between .text.cold and .text.rare so each gets its
       own PT_LOAD segment (check_layout.py requires .text.cold to be alone). */
    .rodata.rare : {
        *(.graninit.rare.ro)
        . = ALIGN(4096);
    }
    /* Rarely-executed PID 1 paths (shutdown, builtins, daemon-reload, panic,
       .text.unlikely*): placed before .rodata so they match before .text's
       catch-all wildcards and sit in their own PT_LOAD segment. */
    .text.rare : {
        *(.text*_RNv*8graninit8shutdown* .text*_RNCNv*8graninit8shutdown*)
        *(.text*_RNv*8graninit7selinux* .text*_RNCNv*8graninit7selinux*)
        *(.text*_RNv*8graninit8builtins* .text*_RNCNv*8graninit8builtins*)
        *(.text*_RNv*8graninit7manager*reload_config* .text*_RNCNv*8graninit7manager*reload_config*)
        *(.text*_RNv*8graninit12report_panic* .text*_RNv*8graninit4limp*)
        *(.text*_RNv*8graninit4init15emergency_shell*)
        *(.text.unlikely*)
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
        *(.text .text.*)
        . = ALIGN(4096);
    }
}
INSERT AFTER .rodata;
