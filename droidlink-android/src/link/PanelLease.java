// SPDX-License-Identifier: MIT OR Apache-2.0
package link;

import java.util.concurrent.TimeUnit;
import static link.Wire.check;

/** A bounded, exclusive override of display zero. It never sends a power
 * key. Releasing the override hands control back to the system's policy. */
final class PanelLease implements AutoCloseable {
    interface Claim { AutoCloseable acquire() throws Exception; }
    private final Screens.Panel panel;
    private final Claim claim;
    private final Runnable disconnect;
    private final long timeoutNanos;
    private AutoCloseable owner;
    private boolean stopped;
    private long deadline;
    private Thread watcher;

    PanelLease(Screens.Panel panel,Claim claim,Runnable disconnect,long milliseconds){
        this.panel=panel;
        this.claim=claim;
        this.disconnect=disconnect;
        timeoutNanos=TimeUnit.MILLISECONDS.toNanos(milliseconds);
    }
    synchronized void heartbeat(){
        if(owner!=null && !stopped)deadline=System.nanoTime()+timeoutNanos;
    }
    synchronized void set(boolean on) throws Exception {
        check(!stopped,"power lease ended");
        if(on){
            release();
            return;
        }
        if(owner==null){
            AutoCloseable reservation=claim.acquire();
            try {
                // Arm recovery before making the first change to the panel.
                if(watcher==null){
                    Thread t=new Thread(this::watch,"display-power-lease");
                    t.setDaemon(true);
                    t.start();
                    watcher=t;
                }
                panel.set(false);
                owner=reservation;
            }finally{
                if(owner==null)reservation.close();
            }
        }
        heartbeat();
        notifyAll();
    }
    private void release() throws Exception {
        if(owner==null)return;
        panel.set(true);
        AutoCloseable previous=owner;
        owner=null;
        previous.close();
    }
    private void watch(){
        synchronized(this){
            while(!stopped){
                long remaining=deadline-System.nanoTime();
                if(owner!=null && remaining<=0)break;
                try {
                    if(owner==null)wait();
                    else TimeUnit.NANOSECONDS.timedWait(this,remaining);
                }catch(InterruptedException cancel){
                    break;
                }
            }
            if(stopped)return;
            stopped=true;
        }
        // Even a stalled host with an open socket must not strand the panel.
        close();
        disconnect.run();
    }
    @Override public synchronized void close(){
        stopped=true;
        notifyAll();
        for(int n=0;owner!=null && n<4;n++){
            try {release();}
            catch(Exception denied){
                if(owner==null)break;
                try {Thread.sleep(40L<<n);}
                catch(InterruptedException ignored){/* complete the restoration attempt */}
            }
        }
        if(owner!=null)System.err.println("display power reset rejected");
    }
}
