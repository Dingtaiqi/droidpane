package link;

import java.util.concurrent.TimeUnit;

/** Only reachable through the explicit --debug-root command. */
final class DebugRoot {
    // Drain every pipeline to EOF so a successful truncation cannot hide a
    // failed dumpsys. Reject absent sections even when the filters exit zero.
    static final String COMMAND =
        "uid=$(id -u) || exit 70; [ \"$uid\" = 0 ] || exit 71; "
        + "set -o pipefail || exit 72; "
        + "display=$(dumpsys display | sed -nE '/mDisplayId=|mLayerStack=|mCurrentDisplayRect=|refreshRate=/p' "
        + "| sed -n '1,60p') || exit 73; [ -n \"$display\" ] || exit 74; "
        + "input=$(dumpsys input | sed -nE '/InboundQueue|PendingEvent|WaitQueue|OutboundQueue|DispatchEnabled/p' "
        + "| sed -n '1,60p') || exit 75; [ -n \"$input\" ] || exit 76; "
        + "printf 'uid=%s\\n[display]\\n%s\\n[input]\\n%s\\n' \"$uid\" \"$display\" \"$input\"";

    static void probe() throws Exception {
        Process p=new ProcessBuilder("su","-c",COMMAND).inheritIO().start();
        if(!p.waitFor(20,TimeUnit.SECONDS)){
            p.destroyForcibly();throw new java.io.IOException("probe timeout");
        }
        switch(p.exitValue()){
            case 0: return;
            case 70: case 71: throw new java.io.IOException("probe could not confirm UID 0");
            case 74: throw new java.io.IOException("no matching display diagnostics");
            case 76: throw new java.io.IOException("no matching input diagnostics");
            default: throw new java.io.IOException("su or diagnostic command failed: "+p.exitValue());
        }
    }
}
