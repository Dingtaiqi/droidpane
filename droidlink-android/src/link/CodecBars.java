package link;

import android.opengl.EGLConfig;
import android.opengl.EGLDisplay;
import android.opengl.EGLContext;
import android.opengl.EGLSurface;
import android.opengl.EGLExt;
import android.view.Surface;

import java.io.IOException;

import static android.opengl.EGL14.*;
import static android.opengl.GLES20.*;
import static link.Wire.check;

/**
 * Opt-in synthetic RGB pattern for devices that disallow shell windows.
 * Uses the encoder's private producer surface only. The display metadata,
 * hardware encoder, wire, decoder and renderer are real. No mirroring or
 * input is performed in this mode.
 */
final class CodecBars implements AutoCloseable {
    private EGLDisplay display=EGL_NO_DISPLAY;
    private EGLContext context=EGL_NO_CONTEXT;
    private EGLSurface surface=EGL_NO_SURFACE;
    private final int width,height;
    private final long interval;
    private long next;

    CodecBars(Surface target,int width,int height,int fps) throws IOException {
        this.width=width;
        this.height=height;
        interval=1000000000L/fps;
        boolean initialized=false;
        try {
            display=eglGetDisplay(EGL_DEFAULT_DISPLAY);
            check(display!=EGL_NO_DISPLAY && eglInitialize(display,null,0,null,0),"lab EGL unavailable");
            int[] attrs={EGL_RED_SIZE,8,EGL_GREEN_SIZE,8,EGL_BLUE_SIZE,8,
                    EGL_RENDERABLE_TYPE,EGL_OPENGL_ES2_BIT,EGL_SURFACE_TYPE,EGL_WINDOW_BIT,
                    EGLExt.EGL_RECORDABLE_ANDROID,EGL_TRUE,EGL_NONE};
            EGLConfig[] configs=new EGLConfig[1];
            int[] count=new int[1];
            check(eglChooseConfig(display,attrs,0,configs,0,1,count,0) && count[0]>0,
                    "lab recordable EGL config unavailable");
            context=eglCreateContext(display,configs[0],EGL_NO_CONTEXT,
                    new int[]{EGL_CONTEXT_CLIENT_VERSION,2,EGL_NONE},0);
            check(context!=EGL_NO_CONTEXT,"lab EGL context unavailable");
            surface=eglCreateWindowSurface(display,configs[0],target,new int[]{EGL_NONE},0);
            check(surface!=EGL_NO_SURFACE && eglMakeCurrent(display,surface,surface,context),
                    "lab encoder surface unavailable");
            glDisable(GL_DITHER);
            glEnable(GL_SCISSOR_TEST);
            initialized=true;
        } finally {if(!initialized)close();}
    }

    // The same worker drains the codec. Submit at most one frame per turn
    // and bound the dequeue timeout by the next scheduled presentation.
    long draw() throws IOException {
        long now=System.nanoTime();
        if(now>=next){
            next=now+interval;
            for(int i=0;i<DisplayLab.COLORS.length;i++){
                int rgb=DisplayLab.COLORS[i];
                int left=i*width/6;
                glScissor(left,0,(i+1)*width/6-left,height);
                glClearColor(((rgb>>16)&255)/255f,((rgb>>8)&255)/255f,(rgb&255)/255f,1);
                glClear(GL_COLOR_BUFFER_BIT);
            }
            int edge=Math.min(12,height/10);
            glScissor((int)((now/4000000L)%width),height-edge,24,edge);
            glClearColor(1,0,1,1);
            glClear(GL_COLOR_BUFFER_BIT);
            check(glGetError()==GL_NO_ERROR && EGLExt.eglPresentationTimeANDROID(display,surface,now)
                    && eglSwapBuffers(display,surface),"lab EGL submission failed");
        }
        return Math.max(0,Math.min(50000,(next-System.nanoTime())/1000));
    }

    @Override public void close(){
        if(display==EGL_NO_DISPLAY)return;
        eglMakeCurrent(display,EGL_NO_SURFACE,EGL_NO_SURFACE,EGL_NO_CONTEXT);
        if(surface!=EGL_NO_SURFACE)eglDestroySurface(display,surface);
        if(context!=EGL_NO_CONTEXT)eglDestroyContext(display,context);
        eglTerminate(display);
        eglReleaseThread();
        display=EGL_NO_DISPLAY;
    }
}
