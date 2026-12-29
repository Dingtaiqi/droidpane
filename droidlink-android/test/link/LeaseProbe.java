// SPDX-License-Identifier: MIT OR Apache-2.0
package link;

import java.io.IOException;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import static link.Wire.check;

final class LeaseProbe {
    public static final class Backend {
        volatile int state,resets;
        boolean deny,failOnce;
        public boolean requestDisplayPower(int id,int requested){
            if(id!=0)throw new AssertionError();
            if(deny)return false;
            if(requested==0){
                resets++;
                if(failOnce){failOnce=false;return false;}
            }
            state=requested;
            return true;
        }
    }
    public static void main(String[] args) throws Exception {
        AtomicBoolean lock=new AtomicBoolean();
        AtomicInteger released=new AtomicInteger();
        PanelLease.Claim claim=()->{
            check(lock.compareAndSet(false,true),"already claimed");
            return ()->{check(lock.compareAndSet(true,false),"double release");released.incrementAndGet();};
        };
        Backend service=new Backend();
        CountDownLatch disconnected=new CountDownLatch(1);
        PanelLease first=new PanelLease(new Screens.Panel(service),claim,disconnected::countDown,350);
        service.deny=true;
        try {first.set(false);throw new AssertionError("denied override");}
        catch(IOException expected){check(!lock.get() && service.resets==0,"claimed on failure");}
        service.deny=false;
        first.set(false);
        first.set(false);
        check(service.state==1 && lock.get(),"exclusive owner");
        try(PanelLease other=new PanelLease(new Screens.Panel(service),claim,()->{},500)){
            try {other.set(false);throw new AssertionError("second lease");}
            catch(IOException expected){check(service.state==1,"foreign reset");}
        }
        for(int n=0;n<5;n++){
            Thread.sleep(100);
            first.heartbeat();
        }
        check(service.state==1 && disconnected.getCount()==1,"live override expired");
        first.set(true);
        check(service.state==0 && !lock.get(),"manual restore");
        first.set(false);
        service.failOnce=true;
        check(disconnected.await(3,TimeUnit.SECONDS),"silent peer not released");
        check(service.state==0 && !lock.get() && service.resets==3,"retry after reset refusal");
        first.close();
        try {first.set(false);throw new AssertionError("expired lease reused");}catch(IOException expected){}
        try(PanelLease last=new PanelLease(new Screens.Panel(service),claim,()->{},2000)){
            last.set(false);
        }
        check(service.state==0 && !lock.get() && released.get()==4,"normal shutdown release");
        System.out.println("JVM panel owner, rejection, heartbeat, expiry, reset retry and close PASS");
    }
}
