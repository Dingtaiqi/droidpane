package link;

import java.util.*;
import java.nio.ByteBuffer;
import java.lang.reflect.Method;
import static link.Wire.*;

/** Poll the source displays independently of the encoder. Never feed our
 * own mirror back into the display set. The source ID is never substituted. */
final class Screens {
    static final class Mode {
        final int width,height,rotation;
        Mode(int w,int h,int r){width=w;height=h;rotation=r;}
        int[] encoded(int w,int h){
            // Requested pixel bounds follow source orientation, aligned to 2.
            if((width>height)!=(w>h)){int t=w;w=h;h=t;}
            double scale=Math.min(1.0,Math.min((double)w/width,(double)h/height));
            return new int[]{Math.max(64,(int)(scale*width)&~1),Math.max(64,(int)(scale*height)&~1)};
        }
    }
    private Map<Integer,Mode> modes=new TreeMap<>();
    private final int target,boundW,boundH;
    private int eventSeq;
    Screens(int id,int w,int h){target=id;boundW=w;boundH=h;}
    Mode source(){return modes.get(target);}

    static Map<Integer,Mode> snapshot() throws Exception {
        Class<?> cls=Class.forName("android.hardware.display.DisplayManagerGlobal");
        Object manager=cls.getMethod("getInstance").invoke(null);
        Method info=cls.getMethod("getDisplayInfo",int.class);
        int[] ids=(int[])cls.getMethod("getDisplayIds").invoke(manager);
        Map<Integer,Mode> result=new TreeMap<>();
        for(int id:ids){
            Object d=info.invoke(manager,id);
            if(d==null)continue;
            Class<?> c=d.getClass();
            if("DroidLink".equals(c.getField("name").get(d)))continue;
            int w=c.getField("logicalWidth").getInt(d),h=c.getField("logicalHeight").getInt(d);
            if(w>0 && h>0)result.put(id,new Mode(w,h,c.getField("rotation").getInt(d)));
        }
        return result;
    }
    boolean update(Wire wire,Map<Integer,Mode> now) throws Exception {
        Set<Integer> ids=new TreeSet<>(modes.keySet());ids.addAll(now.keySet());
        boolean restart=false;
        for(int id:ids){
            Mode a=modes.get(id),b=now.get(id);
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
