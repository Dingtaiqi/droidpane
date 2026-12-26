package link;

import java.util.concurrent.TimeUnit;

/** Only reachable through the explicit --debug-root command. */
final class DebugRoot {
    static void probe() throws Exception {
        String cmd="id -u; dumpsys display | grep -E 'mDisplayId=|mLayerStack=|mCurrentDisplayRect=|refreshRate=' | head -n 60; "
            +"dumpsys input | grep -E 'InboundQueue|PendingEvent|WaitQueue|OutboundQueue|DispatchEnabled' | head -n 60";
        Process p=new ProcessBuilder("su","-c",cmd).inheritIO().start();
        if(!p.waitFor(20,TimeUnit.SECONDS)){
            p.destroyForcibly();throw new java.io.IOException("probe timeout");
        }
        Wire.check(p.exitValue()==0,"su unavailable or permission denied");
    }
}
