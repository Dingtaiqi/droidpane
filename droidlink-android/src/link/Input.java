package link;

import android.os.SystemClock;
import android.view.*;
import java.lang.reflect.Method;
import static link.Wire.*;

final class Input {
    private final Method inject, target;
    private final Object manager;
    private long down;
    private MotionEvent last;

    Input() throws Exception {
        Class<?> c;
        try { c=Class.forName("android.hardware.input.InputManagerGlobal"); }
        catch(ClassNotFoundException e) { c=Class.forName("android.hardware.input.InputManager"); }
        manager=c.getMethod("getInstance").invoke(null);
        inject=c.getMethod("injectInputEvent",InputEvent.class,int.class);
        target=InputEvent.class.getMethod("setDisplayId",int.class);
    }
    private void dispatch(Gesture g,int display,boolean paced) throws Exception {
        int n=g.ids.length;
        MotionEvent.PointerProperties[] ps=new MotionEvent.PointerProperties[n];
        MotionEvent.PointerCoords[] cs=new MotionEvent.PointerCoords[n];
        for(int i=0;i<n;i++){
            ps[i]=new MotionEvent.PointerProperties();
            ps[i].id=g.ids[i];ps[i].toolType=MotionEvent.TOOL_TYPE_FINGER;
            cs[i]=new MotionEvent.PointerCoords();
            cs[i].x=g.x[i];cs[i].y=g.y[i];cs[i].size=1;
            cs[i].pressure=((g.action==1||g.action==6) && g.index==i)?0:1;
        }
        long now=SystemClock.uptimeMillis();
        if(g.action==MotionEvent.ACTION_DOWN) down=now;
        if(paced){
            long wait=down+g.ms-now;
            if(wait>0){
                SystemClock.sleep(wait);
                now=SystemClock.uptimeMillis();
            }
        }
        int action=g.action | (g.index<<MotionEvent.ACTION_POINTER_INDEX_SHIFT);
        MotionEvent event=MotionEvent.obtain(down,now,action,n,ps,cs,
            0,0,1,1,0,0,InputDevice.SOURCE_TOUCHSCREEN,0);
        try {
            target.invoke(event,display);
            check(Boolean.TRUE.equals(inject.invoke(manager,event,1)),"input injection rejected");
            if(last!=null) last.recycle();
            last=g.active.isEmpty()?null:MotionEvent.obtain(event);
        } finally {event.recycle();}
    }
    void run(Wire wire, Frame frame) throws Exception {
        Gesture g=new Gesture();
        int display=frame.display,seq=0;
        try {
            do {
                frame.expect(TOUCH,display,seq++);
                g.update(frame);
                dispatch(g,display,true);
                if(g.active.isEmpty()) break;
                frame=wire.read();
            } while(seq<8000);
            check(g.active.isEmpty(),"incomplete gesture");
            wire.empty(ACK,display,0);
        } finally {
            if(last!=null){
                try {last.setAction(MotionEvent.ACTION_CANCEL);inject.invoke(manager,last,0);}
                finally {last.recycle();last=null;}
            }
        }
    }
    void runLive(Wire wire, Frame start) throws Exception {
        Gesture g=new Gesture();
        int display=start.display,seq=0;
        wire.empty(ACK,display,0);
        try {
            while(true){
                Frame frame;
                try { frame=wire.read(); }
                catch(java.io.EOFException eof) { break; }
                if(frame.type==PING){
                    wire.send(PONG,0,0,frame.seq,System.nanoTime()/1000,new byte[0],0);
                    continue;
                }
                if(frame.type==END) break;
                frame.expect(TOUCH,display,seq++);
                g.update(frame);
                dispatch(g,display,false);
                if(g.active.isEmpty()){
                    seq=0;
                    wire.empty(ACK,display,0);
                }
            }
        } finally {
            if(last!=null){
                try {last.setAction(MotionEvent.ACTION_CANCEL);inject.invoke(manager,last,0);}
                finally {last.recycle();last=null;}
            }
        }
    }
}
