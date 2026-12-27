package link;

import java.util.*;
import java.nio.ByteBuffer;
import java.lang.reflect.Method;
import static link.Wire.*;

/** Poll the source displays independently of the encoder. Never feed our
 * own mirror back into the display set. The source ID is never substituted. */
final class Screens {
    static final String LAB_PREFIX="DroidPaneLab-";
    static String codecName(String socket){return LAB_PREFIX+socket+"-codec";}
    static void pinLab(Mode mode,String expected) throws java.io.IOException {
        if(expected!=null)check(mode!=null && mode.codecBars() && expected.equals(mode.name),
                "private lab identity changed or disappeared");
    }
    static final class Mode {
        final int width,height,rotation;
        final String identity,name;
        Mode(int w,int h,int r){this(w,h,r,null);}
        Mode(int w,int h,int r,String id){this(w,h,r,id,null);}
        Mode(int w,int h,int r,String id,String name){
            width=w;height=h;rotation=r;identity=id;this.name=name;
        }
        boolean lab(){return name!=null && name.startsWith(LAB_PREFIX);}
        boolean codecBars(){return lab() && name.matches(LAB_PREFIX+"dl-[0-9a-f]{32}-codec");}
        boolean sameSource(Mode current){
            return current!=null && Objects.equals(identity,current.identity)
                    && (identity!=null && !lab() && !current.lab() || Objects.equals(name,current.name));
        }
        int[] encoded(int w,int h){
            // Requested pixel bounds follow source orientation, aligned to 2.
            if((width>height)!=(w>h)){int t=w;w=h;h=t;}
            double scale=Math.min(1.0,Math.min((double)w/width,(double)h/height));
            return new int[]{Math.max(64,(int)(scale*width)&~1),Math.max(64,(int)(scale*height)&~1)};
        }
    }
    private Map<Integer,Mode> modes=new TreeMap<>();
    private final int target;
    private int boundW,boundH;
    private int eventSeq;
    Screens(int id,int w,int h){target=id;boundW=w;boundH=h;}
    Mode source(){return modes.get(target);}
    void bounds(int w,int h){boundW=w;boundH=h;}

    static int[] activeIds(Object manager) throws ReflectiveOperationException {
        Class<?> cls=manager.getClass();
        try {
            return (int[])cls.getMethod("getDisplayIds").invoke(manager);
        } catch(NoSuchMethodException unavailable) {
            return (int[])cls.getMethod("getDisplayIds",boolean.class).invoke(manager,false);
        }
    }

    // Android's per-display power override leaves the device interactive.
    // Reset to policy (UNKNOWN) instead of forcing wake/unlock. No power-key
    // fallback on systems where the scoped request is unavailable or denied.
    static final class Panel implements AutoCloseable {
        private final Object manager;
        private final Method power;
        private boolean blanked;
        Panel(Object service) throws ReflectiveOperationException {
            manager=service;
            power=manager.getClass().getMethod("requestDisplayPower",int.class,int.class);
        }
        synchronized void set(boolean on) throws Exception {
            boolean blank=!on;
            if(blanked==blank)return;
            int state=on?android.view.Display.STATE_UNKNOWN:android.view.Display.STATE_OFF;
            check(Boolean.TRUE.equals(power.invoke(manager,0,state)),"display power denied");
            blanked=blank;
        }
        @Override public void close(){
            try {set(true);}
            catch(Exception denied){System.err.println("display power reset rejected");}
        }
    }

    // Retain the binder and reflected method, never a cached DisplayInfo.
    static final class Reader {
        private final Object manager;
        private final Method info;
        Reader() throws ReflectiveOperationException {
            Class<?> cls=Class.forName("android.hardware.display.DisplayManagerGlobal");
            manager=cls.getMethod("getInstance").invoke(null);
            info=cls.getMethod("getDisplayInfo",int.class);
        }
        Panel panel() throws ReflectiveOperationException {return new Panel(manager);}
        Mode source(int id) throws ReflectiveOperationException {
            Object d=info.invoke(manager,id);
            if(d==null)return null;
            Class<?> c=d.getClass();
            String name=(String)c.getField("name").get(d);
            if("DroidLink".equals(name))return null;
            int w=c.getField("logicalWidth").getInt(d),h=c.getField("logicalHeight").getInt(d);
            if(w<=0 || h<=0)return null;
            String identity=null;
            try {
                Object value=c.getField("uniqueId").get(d);
                if(value instanceof String)identity=(String)value;
            } catch(NoSuchFieldException unavailable) {
                // Older display APIs can still report changes of name or geometry.
            }
            return new Mode(w,h,c.getField("rotation").getInt(d),identity,name);
        }
        int findCodecLab(String name) throws Exception {
            check(name!=null && name.matches(LAB_PREFIX+"dl-[0-9a-f]{32}-codec"),"invalid lab name");
            int found=-1;
            for(int id:activeIds(manager)){
                if(id<=0)continue;
                Mode mode=source(id);
                if(mode==null || !name.equals(mode.name))continue;
                check(found<0,"ambiguous lab display");
                requireCodecLab(id,name);
                found=id;
            }
            check(found>0,"private lab not found");
            return found;
        }
        void requireCodecLab(int id,String name) throws Exception {
            Object d=info.invoke(manager,id);
            check(id>0 && d!=null,"lab display unavailable");
            Class<?> c=d.getClass();
            check(c.getField("displayId").getInt(d)==id && c.getField("ownerUid").getInt(d)==2000
                    && (c.getField("flags").getInt(d)&android.view.Display.FLAG_PRIVATE)!=0
                    && name.equals(c.getField("name").get(d)),"invalid lab display");
        }
        Map<Integer,Mode> laboratory(int id,String name) throws Exception {
            requireCodecLab(id,name);
            Mode selected=source(id);
            pinLab(selected,name);
            return Collections.singletonMap(id,selected);
        }
        Map<Integer,Mode> snapshot() throws ReflectiveOperationException {
            Map<Integer,Mode> result=new TreeMap<>();
            for(int id:activeIds(manager)){
                Mode mode=source(id);
                if(mode!=null)result.put(id,mode);
            }
            return result;
        }
    }

    boolean update(Wire wire,Map<Integer,Mode> now) throws Exception {
        Set<Integer> ids=new TreeSet<>(modes.keySet());ids.addAll(now.keySet());
        boolean restart=false;
        for(int id:ids){
            Mode a=modes.get(id),b=now.get(id);
            // IDs can be recycled between two snapshots. Invalidate the old
            // decoder generation even if geometry and orientation are equal.
            if(a!=null && b!=null && a.identity!=null && b.identity!=null
                    && !a.identity.equals(b.identity)){
                wire.send(DISPLAY,0,id,eventSeq++,System.nanoTime()/1000,
                        ByteBuffer.allocate(24).putInt(2).array(),24);
                a=null;
            }
            int code;
            if(a==null)code=1;
            else if(b==null)code=2;
            else if(a.rotation!=b.rotation)code=4;
            else if(a.width!=b.width || a.height!=b.height)code=3;
            else continue;
            if(id==target)restart=true;
            ByteBuffer data=ByteBuffer.allocate(24).putInt(code);
            if(b!=null){
                int[] size=b.encoded(boundW,boundH);
                data.putInt(b.width).putInt(b.height).putInt(b.rotation).putInt(size[0]).putInt(size[1]);
            }
            wire.send(DISPLAY,0,id,eventSeq++,System.nanoTime()/1000,data.array(),24);
        }
        modes=now;
        return restart;
    }
}
