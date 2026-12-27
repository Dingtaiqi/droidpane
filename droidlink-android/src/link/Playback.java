// SPDX-License-Identifier: MIT OR Apache-2.0
package link;
import android.content.Context;
import android.content.ContextWrapper;
import android.content.AttributionSource;
import android.content.pm.PackageManager;
import android.media.AudioAttributes;
import android.media.AudioFormat;
import android.media.AudioManager;
import android.media.AudioRecord;
import android.media.AudioTimestamp;
import android.media.MediaRecorder;
import android.os.Build;
import java.io.IOException;
import java.lang.reflect.Method;
import static link.Wire.*;
import static link.PcmOutput.*;

/**
 * An optional shell playback mix. Never request audio focus, capture the
 * microphone, redirect local output or try to override apps' capture policy.
 * Android's audio-policy System APIs vary across releases. Resolve them only
 * in this dedicated process, after authenticating the audio connection.
 */
final class Playback implements AutoCloseable {
    private String step="shell_context";
    private AudioManager manager;
    private AudioRecord record;
    private Object policy;
    private Method unregister;
    private boolean registered;

    static void stream(Wire wire,Frame request,String expectedLab) throws IOException {
        AudioMode mode=AudioMode.parse(request,expectedLab!=null);
        Playback playback=new Playback();
        try(Playback capture=playback){
            if(mode.lab){
                capture.step="laboratory_identity";
                capture.lab=new Screens.Reader();
                capture.labName=expectedLab;
                capture.labId=capture.lab.findCodecLab(expectedLab);
                capture.verifyLab();
            }
            capture.open(mode);
            capture.copy(wire,mode);
        } catch(Exception | LinkageError failure){
            Throwable cause=failure;
            while(cause.getCause()!=null)cause=cause.getCause();
            // Do not propagate arbitrary service messages or user data.
            String why=cause instanceof SecurityException?"access denied":"unavailable";
            throw new IOException("system playback "+why+" at "+playback.step+
                    " (SDK "+Build.VERSION.SDK_INT+", "+cause.getClass().getSimpleName()+")");
        }
    }

    // createPackageContext may inherit the calling system context's op
    // package. Use only our verified package and the real kernel PID/UID.
    private static final class ShellPlaybackContext extends ContextWrapper {
        private final AttributionSource source;
        ShellPlaybackContext(Context base){
            super(base);
            AttributionSource.Builder identity=new AttributionSource.Builder(android.os.Process.myUid())
                    .setPackageName(base.getPackageName());
            if(Build.VERSION.SDK_INT>=34)identity.setPid(android.os.Process.myPid());
            source=identity.build();
        }
        @Override public String getOpPackageName(){return getPackageName();}
        @Override public AttributionSource getAttributionSource(){return source;}
    }

    private Screens.Reader lab;
    private String labName;
    private int labId;
    private void verifyLab() throws Exception {
        lab.requireCodecLab(labId,labName);
        LabChannel.verify(labName,labId);
    }
    private void open(AudioMode mode) throws Exception {
        step="shell_context";
        Context base=Agent.shellContext();
        check("com.android.shell".equals(base.getPackageName()),"invalid shell package");
        Context shell=Build.VERSION.SDK_INT>=31?new ShellPlaybackContext(base):base;
        step="shell_permissions";
        for(String permission:new String[]{"android.permission.MODIFY_AUDIO_ROUTING",
                "android.permission.RECORD_AUDIO"}){
            if(shell.checkSelfPermission(permission)!=PackageManager.PERMISSION_GRANTED)
                throw new SecurityException();
        }
        manager=shell.getSystemService(AudioManager.class);
        check(manager!=null,"no audio service");
        step="playback_rules";
        Class<?> rule=Class.forName("android.media.audiopolicy.AudioMixingRule");
        Class<?> builder=Class.forName(rule.getName()+"$Builder");
        Object rules=builder.getConstructor().newInstance();
        if(mode.lab){
            AudioMode.shellRule(rule,rules,android.os.Process.myUid());
        } else {
            Method add=builder.getMethod("addRule",AudioAttributes.class,int.class);
            int match=rule.getField("RULE_MATCH_ATTRIBUTE_USAGE").getInt(null);
            for(int usage:new int[]{AudioAttributes.USAGE_MEDIA,AudioAttributes.USAGE_GAME,AudioAttributes.USAGE_UNKNOWN}){
                add.invoke(rules,new AudioAttributes.Builder().setUsage(usage).build(),match);
            }
        }
        Object selection=builder.getMethod("build").invoke(rules);

        step="playback_duplication";
        AudioFormat pcm=new AudioFormat.Builder().setSampleRate(RATE)
                .setChannelMask(AudioFormat.CHANNEL_OUT_STEREO)
                .setEncoding(AudioFormat.ENCODING_PCM_16BIT).build();
        Class<?> mix=Class.forName("android.media.audiopolicy.AudioMix");
        Class<?> mixes=Class.forName(mix.getName()+"$Builder");
        Object route=mixes.getConstructor(rule).newInstance(selection);
        int flags=mix.getField("ROUTE_FLAG_LOOP_BACK").getInt(null)
                |mix.getField("ROUTE_FLAG_RENDER").getInt(null);
        mixes.getMethod("setFormat",AudioFormat.class).invoke(route,pcm);
        mixes.getMethod("setRouteFlags",int.class).invoke(route,flags);
        Object copy=mixes.getMethod("build").invoke(route);
        check((Integer)mix.getMethod("getRouteFlags").invoke(copy)==flags,"invalid route");

        step="audio_policy";
        Class<?> api=Class.forName("android.media.audiopolicy.AudioPolicy");
        Class<?> policies=Class.forName(api.getName()+"$Builder");
        Object configuration=policies.getConstructor(Context.class).newInstance(shell);
        policies.getMethod("addMix",mix).invoke(configuration,copy);
        policy=policies.getMethod("build").invoke(configuration);
        unregister=AudioManager.class.getMethod("unregisterAudioPolicy",api);
        step="policy_registration";
        int status=(Integer)AudioManager.class.getMethod("registerAudioPolicy",api).invoke(manager,policy);
        if(status!=0)throw new SecurityException();
        registered=true;
        step="playback_sink";
        if(Build.VERSION.SDK_INT>=31){
            // app_process has no application binding. The default system
            // context is attributed to "android", which does not own UID
            // 2000. Attach the verified shell context to this sink instead.
            record=attributedSink(shell,mix,copy);
        } else {
            record=(AudioRecord)api.getMethod("createAudioRecordSink",mix).invoke(policy,copy);
        }
        check(record!=null && record.getState()==AudioRecord.STATE_INITIALIZED &&
                record.getAudioSource()==MediaRecorder.AudioSource.class.getField("REMOTE_SUBMIX").getInt(null)
                && record.getSampleRate()==RATE && record.getChannelCount()==CHANNELS
                && record.getAudioFormat()==AudioFormat.ENCODING_PCM_16BIT,"unsupported playback format");
        step="start_capture";
        if(mode.lab)verifyLab();
        record.startRecording();
        check(record.getRecordingState()==AudioRecord.RECORDSTATE_RECORDING,"recording blocked");
    }

    private AudioRecord attributedSink(Context shell,Class<?> mix,Object copy) throws Exception {
        step="shell_attribution";
        check(shell.getAttributionSource().getUid()==android.os.Process.myUid() &&
                "com.android.shell".equals(shell.getAttributionSource().getPackageName()),"invalid shell attribution");
        step="playback_mix_address";
        String address=(String)mix.getMethod("getRegistration").invoke(copy);
        check(address!=null && !address.isEmpty() && !address.equals("0") && address.indexOf(';')<0,
                "missing playback mix address");
        // Select only our registered LOOP_BACK | RENDER mix. An unaddressed
        // REMOTE_SUBMIX could redirect the user's local playback.
        int source=MediaRecorder.AudioSource.class.getField("REMOTE_SUBMIX").getInt(null);
        AudioAttributes.Builder attributes=new AudioAttributes.Builder();
        AudioAttributes.Builder.class.getMethod("setInternalCapturePreset",int.class).invoke(attributes,source);
        AudioAttributes.Builder.class.getMethod("addTag",String.class).invoke(attributes,"addr="+address);
        step="playback_sink";
        int minimum=AudioRecord.getMinBufferSize(RATE,AudioFormat.CHANNEL_IN_STEREO,
                AudioFormat.ENCODING_PCM_16BIT);
        check(minimum>0,"unsupported mix rate");
        AudioRecord.Builder builder=new AudioRecord.Builder()
                .setContext(shell)
                .setAudioFormat(new AudioFormat.Builder().setSampleRate(RATE)
                        .setChannelMask(AudioFormat.CHANNEL_IN_STEREO)
                        .setEncoding(AudioFormat.ENCODING_PCM_16BIT).build())
                .setBufferSizeInBytes(Math.max(minimum,FRAMES*CHANNELS*2*2));
        AudioRecord.Builder.class.getMethod("setAudioAttributes",AudioAttributes.class)
                .invoke(builder,attributes.build());
        return builder.build();
    }

    private void copy(Wire wire,AudioMode mode) throws Exception {
        step="capture_read";
        PcmOutput output=new PcmOutput(wire,mode.adaptive,mode.lab);
        AudioTimestamp timestamp=new AudioTimestamp();
        PcmOutput.Source source=new PcmOutput.Source(){
            public int read(short[] dst,int offset,int length,boolean blocking){
                return record.read(dst,offset,length,
                        blocking?AudioRecord.READ_BLOCKING:AudioRecord.READ_NON_BLOCKING);
            }
            public void time(PcmOutput.Stamp out){
                boolean valid=record.getTimestamp(timestamp,AudioTimestamp.TIMEBASE_MONOTONIC)
                        ==AudioRecord.SUCCESS;
                out.nowUs=System.nanoTime()/1000;
                out.position=timestamp.framePosition;
                out.hardwareNs=valid?timestamp.nanoTime:0;
            }
        };
        long nextCheck=System.nanoTime()+1000000000L;
        for(;;){
            if(mode.lab && System.nanoTime()-nextCheck>=0){
                verifyLab();
                nextCheck=System.nanoTime()+1000000000L;
            }
            output.drain(source);
        }
    }

    @Override public void close(){
        if(record!=null){
            try {record.stop();} catch(RuntimeException ignored){}
            try {record.release();} catch(RuntimeException ignored){}
        }
        if(registered){
            try {unregister.invoke(manager,policy);}
            catch(ReflectiveOperationException | RuntimeException failure){
                // Binder death still revokes this one-process policy.
                System.err.println("playback policy cleanup failed");
            }
        }
    }
}
