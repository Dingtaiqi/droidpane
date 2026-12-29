package link;

import android.os.SystemClock;
import android.view.*;
import java.lang.reflect.Method;
import static link.Wire.*;

final class Input implements Controls.Target {
    private final Method inject;
    private final Binding binding;
    static final class Binding {
        private final Method target,eventDisplay;
        Binding() throws ReflectiveOperationException {
            target=InputEvent.class.getMethod("setDisplayId",int.class);
            eventDisplay=InputEvent.class.getMethod("getDisplayId");
        }
        void bind(InputEvent event,int display) throws Exception {
            target.invoke(event,display);
            check((Integer)eventDisplay.invoke(event)==display,"input display redirection");
        }
    }
    private final Screens.Reader reader;
    private final Screens.Mode initial;
    private final int boundDisplay;
    private final Object manager;
    private long down;
    private MotionEvent last;
    private PanelLease panel;
    private android.net.LocalSocket controlSocket;

    Input(int display,String expectedLab) throws Exception {
        boundDisplay=display;
        reader=new Screens.Reader();
        initial=reader.source(display);
        Screens.pinLab(initial,expectedLab);
        check(initial!=null,"input display unavailable");
        binding=new Binding();
        if(initial.codecBars()){
            reader.requireCodecLab(display,initial.name);
            LabChannel.verify(initial.name,display);
            manager=null;
            inject=null;
            return;
        }
        Class<?> c;
        try { c=Class.forName("android.hardware.input.InputManagerGlobal"); }
        catch(ClassNotFoundException e) { c=Class.forName("android.hardware.input.InputManager"); }
        manager=c.getMethod("getInstance").invoke(null);
        inject=c.getMethod("injectInputEvent",InputEvent.class,int.class);
    }
    private void verify(int display) throws Exception {
        check(boundDisplay==display && initial.sameSource(reader.source(display)),
                "input display changed or disabled");
    }
    private void dispatch(Gesture g,int display,boolean paced) throws Exception {
        check(!initial.lab(),"touch is disabled on test displays");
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
            event(event,display);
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
        verify(display);
        binding.bind(e,display);
        if(initial.codecBars()){
            LabChannel.send(initial.name,display,e);
            return;
        }
        // Wait until a paste has been dispatched before overwriting the
        // clipboard for a later IME commit. Pointer updates only wait for acceptance.
        int mode=e instanceof KeyEvent && ((KeyEvent)e).getKeyCode()==KeyEvent.KEYCODE_PASTE ? 2 : 1;
        check(Boolean.TRUE.equals(inject.invoke(manager,e,mode)),"input rejected");
    }

    static KeyEvent keyEvent(int action,int code,int meta){
        long t=SystemClock.uptimeMillis();
        return new KeyEvent(t,t,action,code,0,meta,KeyCharacterMap.VIRTUAL_KEYBOARD,0,0,
                InputDevice.SOURCE_KEYBOARD);
    }
    @Override public void key(int display,int code,int meta) throws Exception {
        KeyEvent downEvent=keyEvent(KeyEvent.ACTION_DOWN,code,meta);
        event(downEvent,display);
        event(KeyEvent.changeAction(downEvent,KeyEvent.ACTION_UP),display);
    }

    @Override public void text(int display,String s,boolean paste) throws Exception {
        check(!initial.lab(),"lab text disabled");
        // Simple typing must never change the clipboard as a side effect of
        // a missing keyboard mapping. Deliver an IME commit or paste atomically.
        if(!paste && s.chars().allMatch(c->c>=32 && c<127)){
            KeyCharacterMap keyboard=KeyCharacterMap.load(KeyCharacterMap.VIRTUAL_KEYBOARD);
            check(s.length()<=1024,"key sequence too long");
            KeyEvent[] keys=keyboard.getEvents(s.toCharArray());
            check(keys!=null && keys.length!=0,"no keyboard mapping");
            for(KeyEvent k:keys)event(k,display);
            return;
        }
        verify(display);
        Data.putText(s);
        key(display,KeyEvent.KEYCODE_PASTE,0);
    }

    @Override public String copy(int display) throws Exception {
        check(!initial.lab(),"lab clipboard disabled");
        verify(display);
        long before=Data.clipTimestamp();
        key(display,KeyEvent.KEYCODE_COPY,0);
        for(int i=0;i<20;i++){
            SystemClock.sleep(20);
            verify(display);
            long after=Data.clipTimestamp();
            if(after<=0 || after<=before)continue;
            android.content.ClipData clip=Data.currentClip();
            check(clip!=null && clip.getDescription().getTimestamp()==after,"clipboard changed");
            return Data.plainText(clip);
        }
        throw new java.io.IOException("clipboard unavailable or unchanged");
    }

    static MotionEvent scrollEvent(int x,int y,int v,int h){
        MotionEvent.PointerProperties p=new MotionEvent.PointerProperties();
        p.id=0;p.toolType=MotionEvent.TOOL_TYPE_MOUSE;
        MotionEvent.PointerCoords c=new MotionEvent.PointerCoords();
        c.x=x;c.y=y;
        c.setAxisValue(MotionEvent.AXIS_VSCROLL,v/120f);
        c.setAxisValue(MotionEvent.AXIS_HSCROLL,h/120f);
        long t=SystemClock.uptimeMillis();
        return MotionEvent.obtain(t,t,MotionEvent.ACTION_SCROLL,1,
            new MotionEvent.PointerProperties[]{p},new MotionEvent.PointerCoords[]{c},0,0,
            1,1,KeyCharacterMap.VIRTUAL_KEYBOARD,0,InputDevice.SOURCE_MOUSE,0);
    }
    @Override public void scroll(int display,int x,int y,int v,int h) throws Exception {
        MotionEvent e=scrollEvent(x,y,v,h);
        try {event(e,display);} finally {e.recycle();}
    }
    @Override public void screenPower(int display,boolean on) throws Exception {
        check(display==0 && boundDisplay==0 && !initial.lab(),"default display required");
        if(!on)verify(display);
        if(panel==null){
            if(on)return;
            check(controlSocket!=null,"persistent input required");
            panel=new PanelLease(reader.panel(),
                    ()->new android.net.LocalServerSocket("droidpane-panel-0"),
                    ()->{try {controlSocket.close();} catch(java.io.IOException ignored){}},
                    6000);
            Runtime.getRuntime().addShutdownHook(new Thread(panel::close));
        }
        panel.set(on);
    }

    @Override public void cancel() throws Exception {
        if(last!=null) {
            try {
                verify(boundDisplay);
                last.setAction(MotionEvent.ACTION_CANCEL);
                check(Boolean.TRUE.equals(inject.invoke(manager,last,0)),"cancel rejected");
            } finally {last.recycle();last=null;}
        }
    }

    void runLive(Wire wire, Frame start,android.net.LocalSocket socket) throws Exception {
        controlSocket=socket;
        Gesture g=new Gesture();
        int display=start.display,seq=0;
        Controls controls=new Controls(this,display,initial.lab());
        wire.empty(ACK,display,0);
        try {
            while(true){
                Frame frame;
                try { frame=wire.read(); }
                catch(java.io.EOFException eof) { break; }
                if(panel!=null)panel.heartbeat();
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
            if(panel!=null)panel.close();
            cancel();
        }
    }
}
