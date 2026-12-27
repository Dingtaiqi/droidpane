package link;

import android.content.Context;
import android.content.pm.PackageManager;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.Paint;
import android.graphics.PixelFormat;
import android.hardware.display.DisplayManager;
import android.hardware.display.VirtualDisplay;
import android.media.Image;
import android.media.ImageReader;
import android.os.Build;
import android.os.Handler;
import android.os.Looper;
import android.os.SystemClock;
import android.view.Display;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.Surface;
import android.view.View;
import android.view.WindowManager;
import android.view.WindowManager.LayoutParams;

import java.nio.ByteBuffer;
import static link.Wire.check;

/**
 * A short, opt-in test fixture. No activity, task, overlay, input injection,
 * keyguard API, clipboard, power management or settings changes. All drawing
 * and input callbacks belong to a private presentation on a new display.
 */
public final class DisplayLab {
    private static final int WIDTH=540, HEIGHT=960, DPI=200;
    static final int[] COLORS={Color.BLACK,Color.WHITE,Color.RED,Color.GREEN,Color.BLUE,0xff808080};
    private final Handler ui=new Handler(Looper.getMainLooper());
    private final String name;
    private final boolean codecBars,fixed;
    private final int width,height;
    private final int duration;
    private VirtualDisplay screen;
    private ImageReader sink;
    private WindowManager windows;
    private Screens.Reader displays;
    private LabChannel channel;
    private Bars bars;
    private int display=-1,frames,verified,phase;
    private boolean ownFocus,ended;
    private long start;
    private String step="context";
    private Screens.Mode last;

    private DisplayLab(String socket,int seconds,boolean codecBars,String size){
        fixed=size!=null;
        width=fixed?Integer.parseInt(size.substring(0,size.indexOf('x'))):WIDTH;
        height=fixed?Integer.parseInt(size.substring(size.indexOf('x')+1)):HEIGHT;
        this.codecBars=codecBars;
        name=codecBars?Screens.codecName(socket):Screens.LAB_PREFIX+socket;
        duration=seconds*1000;
    }

    private static void log(String line){
        System.out.println(line);
        System.out.flush();
    }

    private static Context shellContext() throws Exception {
        Class<?> activity=Class.forName("android.app.ActivityThread");
        Object thread=activity.getMethod("systemMain").invoke(null);
        Context system=(Context)activity.getMethod("getSystemContext").invoke(thread);
        Context shell=system.createPackageContext("com.android.shell",0);
        check(shell.getApplicationInfo().uid==android.os.Process.myUid(),"shell context unavailable");
        return shell;
    }

    // app_process does not receive bindApplication. Some Android releases
    // require an initialized process-local shared memory object for window
    // rendering, even when attaching only to a private display. Use a new
    // empty allocation owned by this process, never the system server's FD.
    private static void initWindowRuntime() throws Exception {
        Class<?> memory;
        try {memory=Class.forName("com.android.internal.os.ApplicationSharedMemory");}
        catch(ClassNotFoundException unavailable){return;}
        try {memory.getMethod("getInstance").invoke(null);}
        catch(java.lang.reflect.InvocationTargetException failure){
            if(!(failure.getCause() instanceof IllegalStateException))throw failure;
            Object local=memory.getMethod("create").invoke(null);
            memory.getMethod("setInstance",memory).invoke(null,local);
        }
    }

    private static int flag(Class<?> cls,String name){
        try { return cls.getField(name).getInt(null); }
        catch(ReflectiveOperationException | SecurityException unavailable){ return 0; }
    }

    private static int focusFlags(Context shell){
        // Do not make a window focusable on devices with only global focus.
        if(shell.checkSelfPermission("android.permission.ADD_TRUSTED_DISPLAY")!=PackageManager.PERMISSION_GRANTED)
            return 0;
        int trusted=flag(DisplayManager.class,"VIRTUAL_DISPLAY_FLAG_TRUSTED");
        int own=flag(DisplayManager.class,"VIRTUAL_DISPLAY_FLAG_OWN_FOCUS");
        int local=flag(DisplayManager.class,"VIRTUAL_DISPLAY_FLAG_STEAL_TOP_FOCUS_DISABLED");
        return trusted==0 || own==0 || local==0 ? 0 : trusted|own|local;
    }

    private ImageReader reader(int width,int height){
        ImageReader r=ImageReader.newInstance(width,height,PixelFormat.RGBA_8888,3);
        r.setOnImageAvailableListener(this::image,ui);
        return r;
    }

    private void create() throws Exception {
        Context shell=shellContext();
        DisplayManager dm=shell.getSystemService(DisplayManager.class);
        step="create";
        sink=reader(width,height);
        // PUBLIC and AUTO_MIRROR are deliberately absent. A missing presentation
        // can only produce a blank sink. Do not opt out of the user's lock state.
        int flags=DisplayManager.VIRTUAL_DISPLAY_FLAG_OWN_CONTENT_ONLY
                |flag(DisplayManager.class,"VIRTUAL_DISPLAY_FLAG_DESTROY_CONTENT_ON_REMOVAL")
                |flag(DisplayManager.class,"VIRTUAL_DISPLAY_FLAG_SUPPORTS_TOUCH");
        int focus=codecBars?0:focusFlags(shell);
        if(focus!=0){
            try {screen=dm.createVirtualDisplay(name,width,height,DPI,sink.getSurface(),flags|focus);}
            catch(SecurityException | IllegalArgumentException denied){log("LAB_LIMIT capability=focus");}
        }
        if(screen==null){
            focus=0;
            screen=dm.createVirtualDisplay(name,width,height,DPI,sink.getSurface(),flags);
        }
        check(screen!=null,"no private display");
        step="identity";
        Display d=screen.getDisplay();
        display=d.getDisplayId();
        check(display>Display.DEFAULT_DISPLAY && d.isValid() && name.equals(d.getName())
                && (d.getFlags()&Display.FLAG_PRIVATE)!=0,"wrong display");
        int owner=(Integer)Display.class.getMethod("getOwnerUid").invoke(d);
        check(owner==android.os.Process.myUid(),"wrong owner");
        int own=flag(Display.class,"FLAG_OWN_FOCUS");
        int local=flag(Display.class,"FLAG_STEAL_TOP_FOCUS_DISABLED");
        ownFocus=focus!=0 && own!=0 && local!=0 && (d.getFlags()&(own|local))==(own|local);
        displays=new Screens.Reader();
        if(codecBars){
            step="metadata";
            displays.requireCodecLab(display,name);
            // A detached View consumes only synthetic lab events. No window
            // registration, requestFocus or system input injection is needed.
            try {
                initWindowRuntime();
                Context localContext=shell.createDisplayContext(d);
                check(localContext.getDisplay().getDisplayId()==display,"display context redirected");
                new Input.Binding();
                bars=new Bars(localContext);
            } catch(Exception unavailable){
                log("LAB_LIMIT capability=local_input class="+unavailable.getClass().getName());
            }
            channel=new LabChannel(name,display,ui,bars);
            ui.post(this::tick);
            return;
        }
        step="window_runtime";
        initWindowRuntime();
        step="window_context";
        Context context=shell.createWindowContext(d,LayoutParams.TYPE_PRIVATE_PRESENTATION,null);
        check(context.getDisplay().getDisplayId()==display,"window context redirected");
        step="window_service";
        windows=context.getSystemService(WindowManager.class);
        step="new_view";
        bars=new Bars(context);
        int windowFlags=LayoutParams.FLAG_LAYOUT_IN_SCREEN
                |(ownFocus?LayoutParams.FLAG_ALT_FOCUSABLE_IM:LayoutParams.FLAG_NOT_FOCUSABLE);
        LayoutParams p=new LayoutParams(LayoutParams.MATCH_PARENT,LayoutParams.MATCH_PARENT,
                LayoutParams.TYPE_PRIVATE_PRESENTATION,windowFlags,PixelFormat.OPAQUE);
        p.setTitle(name);
        p.setFitInsetsTypes(0);
        p.windowAnimations=0;
        step="add_view";
        windows.addView(bars,p);
        step="first_frame";
        ui.postDelayed(()->{if(start==0)finish("no_frame");},4500);
        ui.post(this::tick);
    }

    private static final class Bars extends View {
        final Paint paint=new Paint();
        int keyDown,keyUp,scroll,touch;
        Bars(Context context){super(context);}
        @Override protected void onDraw(Canvas canvas){
            int w=getWidth(),h=getHeight();
            for(int i=0;i<COLORS.length;i++){
                paint.setColor(COLORS[i]);
                canvas.drawRect(i*w/6,0,(i+1)*w/6,h,paint);
            }
            int x=(int)((SystemClock.elapsedRealtime()/4)%w);
            paint.setColor(Color.MAGENTA);
            canvas.drawRect(x,0,x+24,12,paint);
        }
        @Override public boolean dispatchKeyEvent(KeyEvent event){
            if(event.getAction()==KeyEvent.ACTION_DOWN)keyDown++;
            if(event.getAction()==KeyEvent.ACTION_UP)keyUp++;
            return true;
        }
        @Override public boolean dispatchGenericMotionEvent(MotionEvent event){
            if(event.getActionMasked()==MotionEvent.ACTION_SCROLL)scroll++;
            return true;
        }
        @Override public boolean dispatchTouchEvent(MotionEvent event){touch++;return true;}
    }

    // Verify just six RGB samples on our own surface, without saving images.
    private static boolean matches(Image frame){
        Image.Plane plane=frame.getPlanes()[0];
        ByteBuffer pixels=plane.getBuffer();
        int offset=pixels.position()+frame.getHeight()/2*plane.getRowStride();
        for(int i=0;i<COLORS.length;i++){
            int p=offset+((2*i+1)*frame.getWidth()/12)*plane.getPixelStride();
            for(int channel=0;channel<3;channel++){
                int expected=(COLORS[i]>>(16-8*channel))&255;
                if(Math.abs((pixels.get(p+channel)&255)-expected)>8)return false;
            }
        }
        return true;
    }

    private void image(ImageReader reader){
        if(ended || reader!=sink)return;
        try(Image frame=reader.acquireLatestImage()){
            if(frame==null)return;
            frames++;
            if(!codecBars && matches(frame))verified++;
        } catch(Throwable failure){fail(failure);}
    }

    private void request(int next){
        phase=next;
        log("LAB_REQUEST display="+display+" phase="+phase+" elapsedMs="+elapsed());
        if(phase<3){
            try {
                if(Build.VERSION.SDK_INT>=36){
                    screen.setRotation(phase==1?Surface.ROTATION_90:Surface.ROTATION_0);
                    return;
                }
            } catch(UnsupportedOperationException | IllegalArgumentException | SecurityException ignored){}
            log("LAB_LIMIT capability=rotation");
            resize(phase==1?HEIGHT:WIDTH,phase==1?WIDTH:HEIGHT);
        } else resize(432,768);
    }

    private void resize(int width,int height){
        ImageReader previous=sink;
        sink=reader(width,height);
        try {
            screen.resize(width,height,DPI);
            screen.setSurface(sink.getSurface());
        } finally {previous.close();}
    }

    private long elapsed(){return start==0?0:SystemClock.elapsedRealtime()-start;}

    private void tick(){
        if(ended)return;
        try {
            check(screen.getDisplay().isValid() && screen.getDisplay().getDisplayId()==display
                    && name.equals(screen.getDisplay().getName()),"display lost");
            if(!codecBars)bars.invalidate();
            if(start!=0 && elapsed()>=duration){finish("ok");return;}
            if(!fixed && start!=0 && phase<3 && elapsed()>=(phase+1)*duration/4)request(phase+1);
            if(codecBars || verified>0 && bars.isAttachedToWindow() && bars.getDisplay().getDisplayId()==display){
                Screens.Mode mode=displays.source(display);
                check(mode!=null,"missing display metadata");
                if(last==null || last.width!=mode.width || last.height!=mode.height || last.rotation!=mode.rotation){
                    boolean initial=last==null;
                    if(initial)start=SystemClock.elapsedRealtime();
                    last=mode;
                    boolean local=codecBars && bars!=null;
                    log((initial?"LAB_READY":"LAB_STATE")+" display="+display+" width="+mode.width
                            +" height="+mode.height+" rotation="+mode.rotation+" name="+name
                            +" source="+(codecBars?"codec-bars":"window")
                            +" LAB_LOCAL_INPUT="+local+" keys="+(local || ownFocus && bars.hasWindowFocus()?1:0)
                            +" scroll="+(local || ownFocus?1:0)
                            +" phase="+phase+" elapsedMs="+elapsed());
                    step="running";
                }
            }
            ui.postDelayed(this::tick,40);
        } catch(Throwable failure){fail(failure);}
    }

    private static String diagnostic(Throwable failure){
        // Never print free-form Binder messages, IDs, user strings or package
        // names. Report only known framework terms useful for the window path.
        String message=String.valueOf(failure.getMessage()).toLowerCase(java.util.Locale.ROOT);
        StringBuilder words=new StringBuilder();
        for(String token:message.split("[^a-z]+")){
            switch(token){
                case "unknown": case "no": case "not": case "process": case "registered":
                case "uid": case "pid": case "window": case "session": case "creating":
                case "found": case "application": case "token": case "invalid": case "denied":
                case "permission": case "display": case "allowed": case "calling": case "caller":
                case "initialized": case "null": case "manager":
                    if(words.length()!=0)words.append('_');
                    words.append(token);
                    if(words.length()>96)return words.toString();
            }
        }
        return words.length()==0?"unspecified":words.toString();
    }

    private void fail(Throwable failure){
        while(failure.getCause()!=null)failure=failure.getCause();
        StackTraceElement[] trace=failure.getStackTrace();
        StringBuilder where=new StringBuilder();
        for(int i=0;i<Math.min(trace.length,10);i++){
            if(i!=0)where.append(',');
            where.append(trace[i].getClassName()).append('.').append(trace[i].getMethodName());
        }
        log("LAB_ERROR step="+step+" class="+failure.getClass().getName()
                +" reason="+diagnostic(failure)+" where="+where);
        finish("error");
    }

    private void finish(String result){
        if(ended)return;
        ended=true;
        ui.removeCallbacksAndMessages(null);
        try {if(channel!=null)channel.close();}
        catch(java.io.IOException failure){result="channel_cleanup";}
        try {if(bars!=null && bars.isAttachedToWindow())windows.removeViewImmediate(bars);}
        catch(RuntimeException failure){result="window_cleanup";}
        try {if(screen!=null)screen.release();}
        catch(RuntimeException failure){result="display_cleanup";}
        try {if(sink!=null)sink.close();}
        catch(RuntimeException failure){result="sink_cleanup";}
        log("LAB_RESULT display="+display+" status="+result+" elapsedMs="+elapsed()
                +" source="+(codecBars?"codec-bars":"window")+" LAB_LOCAL_INPUT="+(codecBars && bars!=null)
                +" frames="+frames+" verified="+verified
                +" keyDown="+(bars==null?0:bars.keyDown)
                +" keyUp="+(bars==null?0:bars.keyUp)+" scroll="+(bars==null?0:bars.scroll)
                +" touch="+(bars==null?0:bars.touch));
        System.exit("ok".equals(result)?0:1);
    }

    public static void main(String[] args) throws Exception {
        check(android.os.Process.myUid()==2000,"shell UID required");
        boolean codecBars=(args.length==3 || args.length==4) && args[2].equals("--codec-bars");
        String size=args.length==4?args[3]:null;
        check(size==null || size.matches("1280x720|720x1280|1920x1080|1080x1920"),
                "expected fixed 720p or 1080p geometry");
        check((args.length==2 || codecBars) && args[0].matches("dl-[0-9a-f]{32}"),"invalid lab name");
        String socket=args[0];
        Runtime.getRuntime().addShutdownHook(new Thread(()->Agent.cleanup(socket)));
        Thread watchdog=new Thread(()->{
            SystemClock.sleep(59000);
            Agent.cleanup(socket);
            android.os.Process.killProcess(android.os.Process.myPid());
        });
        watchdog.setDaemon(true);
        watchdog.start();
        int seconds=Integer.parseInt(args[1]);
        check(seconds>=4 && seconds<=52 && Build.VERSION.SDK_INT>=31,"expected 4..52 seconds, Android 12+");
        if(Looper.getMainLooper()==null)Looper.prepareMainLooper();
        DisplayLab lab=new DisplayLab(socket,seconds,codecBars,size);
        try {lab.create();Looper.loop();}
        catch(Throwable failure){lab.fail(failure);}
        finally {Agent.cleanup(socket);}
    }
}
