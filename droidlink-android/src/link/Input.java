package link;

import android.os.SystemClock;
import android.view.*;
import java.lang.reflect.Method;
import static link.Wire.*;

final class Input implements Controls.Target {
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
            cancel();
        }
    }
    private void event(InputEvent e,int display) throws Exception {
        target.invoke(e,display);
        check(Boolean.TRUE.equals(inject.invoke(manager,e,1)),"input rejected");
    }

    @Override public void key(int display,int code,int meta) throws Exception {
        long t=SystemClock.uptimeMillis();
        KeyEvent downEvent=new KeyEvent(t,t,KeyEvent.ACTION_DOWN,code,0,meta,
            KeyCharacterMap.VIRTUAL_KEYBOARD,0,0,InputDevice.SOURCE_KEYBOARD);
        event(downEvent,display);
        event(KeyEvent.changeAction(downEvent,KeyEvent.ACTION_UP),display);
    }

    @Override public void text(int display,String s,boolean paste) throws Exception {
        // Prefer key events for simple typing. An IME commit or an explicit
        // paste is delivered in one operation, never split into surrogate halves.
        if(!paste && s.length()<=128 && s.chars().allMatch(c->c>=32 && c<127)){
            KeyEvent[] keys=KeyCharacterMap.load(KeyCharacterMap.VIRTUAL_KEYBOARD).getEvents(s.toCharArray());
            if(keys!=null && keys.length!=0){
                for(KeyEvent k:keys)event(k,display);
                return;
            }
        }
        Data.putText(s);
        key(display,KeyEvent.KEYCODE_PASTE,0);
    }

    @Override public String copy(int display) throws Exception {
        android.content.ClipData old=Data.currentClip();
        long before=old==null?-1:old.getDescription().getTimestamp();
        key(display,KeyEvent.KEYCODE_COPY,0);
        for(int i=0;i<20;i++){
            SystemClock.sleep(20);
            android.content.ClipData clip=Data.currentClip();
            if(clip==null || clip.getItemCount()==0)continue;
            CharSequence text=clip.getItemAt(0).getText();
            if(text==null)continue;
            boolean changed=old==null || old.getItemCount()==0 ||
                clip.getDescription().getTimestamp()!=before ||
                !text.toString().contentEquals(String.valueOf(old.getItemAt(0).getText()));
            if(changed)return text.toString();
        }
        throw new java.io.IOException("clipboard unavailable or unchanged");
    }

    @Override public void scroll(int display,int x,int y,int v,int h) throws Exception {
        MotionEvent.PointerProperties p=new MotionEvent.PointerProperties();
        p.id=0;p.toolType=MotionEvent.TOOL_TYPE_MOUSE;
        MotionEvent.PointerCoords c=new MotionEvent.PointerCoords();
        c.x=x;c.y=y;
        c.setAxisValue(MotionEvent.AXIS_VSCROLL,v/120f);
        c.setAxisValue(MotionEvent.AXIS_HSCROLL,h/120f);
        long t=SystemClock.uptimeMillis();
        MotionEvent e=MotionEvent.obtain(t,t,MotionEvent.ACTION_SCROLL,1,
            new MotionEvent.PointerProperties[]{p},new MotionEvent.PointerCoords[]{c},0,0,
            1,1,KeyCharacterMap.VIRTUAL_KEYBOARD,0,InputDevice.SOURCE_MOUSE,0);
        try {event(e,display);} finally {e.recycle();}
    }
    @Override public void cancel() throws Exception {
        if(last!=null) {
            try {
                last.setAction(MotionEvent.ACTION_CANCEL);
                check(Boolean.TRUE.equals(inject.invoke(manager,last,0)),"cancel rejected");
            } finally {last.recycle();last=null;}
        }
    }

    void runLive(Wire wire, Frame start) throws Exception {
        Gesture g=new Gesture();
        int display=start.display,seq=0;
        Controls controls=new Controls(this,display);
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
                if(frame.type==END){frame.expect(END,display,0);break;}
                if(frame.type!=TOUCH){
                    controls.apply(wire,frame);
                    if(frame.type==CANCEL_TOUCH){seq=0;g=new Gesture();}
                    continue;
                }
                frame.expect(TOUCH,display,seq++);
                g.update(frame);
                dispatch(g,display,false);
                if(g.active.isEmpty()){
                    seq=0;g=new Gesture();
                    wire.empty(ACK,display,0);
                }
            }
        } finally {
            cancel();
        }
    }
}
