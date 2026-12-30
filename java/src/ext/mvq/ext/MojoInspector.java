package mvq.ext;

import java.io.File;
import java.lang.reflect.Array;
import java.lang.reflect.Field;
import java.lang.reflect.Modifier;
import java.net.URI;
import java.net.URL;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collection;
import java.util.Collections;
import java.util.Comparator;
import java.util.HashSet;
import java.util.IdentityHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.TreeMap;
import org.apache.maven.artifact.Artifact;
import org.apache.maven.execution.MavenSession;
import org.apache.maven.execution.MojoExecutionEvent;
import org.apache.maven.model.Build;
import org.apache.maven.model.Dependency;
import org.apache.maven.model.DependencyManagement;
import org.apache.maven.plugin.MojoExecution;
import org.apache.maven.plugin.descriptor.MojoDescriptor;
import org.apache.maven.plugin.descriptor.PluginDescriptor;
import org.apache.maven.project.MavenProject;
import org.apache.maven.toolchain.Toolchain;
import org.apache.maven.toolchain.ToolchainManager;

/**
 * Reflectively inspects maven-compiler-plugin compile/testCompile mojos and collects
 * deterministic facts before any mojo field is mutated.
 */
final class MojoInspector {

    /**
     * Known opaque Maven/Plexus/Aether DI services and per-run objects omitted from {@code cfg}.
     * Anything not in this set and not a recognised value/model type is emitted as
     * {@code field=<opaque:className>} and never skipped silently.
     */
    private static final Set<String> OPAQUE_SERVICE_TYPES = new HashSet<String>(Arrays.asList(
            "org.apache.maven.plugin.logging.Log",
            "org.apache.maven.execution.MavenSession",
            "org.apache.maven.project.MavenProject",
            "org.apache.maven.plugin.MojoExecution",
            "org.apache.maven.artifact.Artifact",
            "org.apache.maven.toolchain.ToolchainManager",
            "org.codehaus.plexus.compiler.manager.CompilerManager",
            "org.apache.maven.repository.RepositorySystem",
            "org.eclipse.aether.RepositorySystem",
            "org.apache.maven.artifact.handler.manager.ArtifactHandlerManager",
            "org.apache.maven.artifact.resolver.ResolutionErrorHandler",
            "org.codehaus.plexus.languages.java.jpms.LocationManager"
    ));

    /**
     * Per-run or internal computed fields whose declared type is a generic collection/map.
     */
    private static final Set<String> OMITTED_INTERNAL_FIELDS = new HashSet<String>(Arrays.asList(
            "org.apache.maven.plugin.AbstractMojo.pluginContext",
            "org.apache.maven.plugin.compiler.CompilerMojo.classpathElements",
            "org.apache.maven.plugin.compiler.CompilerMojo.modulepathElements",
            "org.apache.maven.plugin.compiler.CompilerMojo.pathElements",
            "org.apache.maven.plugin.compiler.TestCompilerMojo.classpathElements",
            "org.apache.maven.plugin.compiler.TestCompilerMojo.modulepathElements",
            "org.apache.maven.plugin.compiler.TestCompilerMojo.pathElements"
    ));

    /**
     * Fields already represented by dedicated {@code decide} keys ({@code src}, {@code cp},
     * {@code output}, {@code generated}, {@code project}).
     */
    private static final Set<String> DEDICATED_KEY_FIELDS = new HashSet<String>(Arrays.asList(
            "compileSourceRoots",
            "compilePath",
            "testPath",
            "outputDirectory",
            "generatedSourcesDirectory",
            "generatedTestSourcesDirectory",
            "basedir"
    ));

    /**
     * Known nested configuration model classes whose declared fields are flattened completely.
     */
    private static final Set<String> FLATTENED_MODEL_TYPES = new HashSet<String>(Arrays.asList(
            "org.apache.maven.plugin.compiler.DependencyCoordinate",
            "org.apache.maven.plugin.compiler.DependencyExclusion",
            "org.apache.maven.model.Exclusion"
    ));

    private MojoInspector() {}

    static final class MojoHandle {
        final Field skipField;
        final Field forkField;
        final Field executableField;
        final Field outputDirectoryField;
        final Field compileSourceRootsField;
        final Field generatedSourcesField; // nullable
        final Field projectArtifactField; // nullable
        final Field multiReleaseOutputField; // nullable
        final Field releaseField; // nullable
        final Field useIncrementalCompilationField; // nullable
        final Field annotationProcessorPathsField; // nullable
        final Field toolchainManagerField; // nullable
        final Field jdkToolchainField; // nullable
        final Field buildDirectoryField; // nullable
        final Field basedirField; // nullable

        MojoHandle(
                Field skipField,
                Field forkField,
                Field executableField,
                Field outputDirectoryField,
                Field compileSourceRootsField,
                Field generatedSourcesField,
                Field projectArtifactField,
                Field multiReleaseOutputField,
                Field releaseField,
                Field useIncrementalCompilationField,
                Field annotationProcessorPathsField,
                Field toolchainManagerField,
                Field jdkToolchainField,
                Field buildDirectoryField,
                Field basedirField) {
            this.skipField = skipField;
            this.forkField = forkField;
            this.executableField = executableField;
            this.outputDirectoryField = outputDirectoryField;
            this.compileSourceRootsField = compileSourceRootsField;
            this.generatedSourcesField = generatedSourcesField;
            this.projectArtifactField = projectArtifactField;
            this.multiReleaseOutputField = multiReleaseOutputField;
            this.releaseField = releaseField;
            this.useIncrementalCompilationField = useIncrementalCompilationField;
            this.annotationProcessorPathsField = annotationProcessorPathsField;
            this.toolchainManagerField = toolchainManagerField;
            this.jdkToolchainField = jdkToolchainField;
            this.buildDirectoryField = buildDirectoryField;
            this.basedirField = basedirField;
        }
    }

    static final class Facts {
        final List<String> decideArgs; // [k1, v1, k2, v2, ...]
        final File rawOutputDirectory;
        final File generatedSourcesDirectory;
        final File statusDirectory;
        final Artifact projectArtifact;
        final boolean hasExistingSourceRoot;

        Facts(
                List<String> decideArgs,
                File rawOutputDirectory,
                File generatedSourcesDirectory,
                File statusDirectory,
                Artifact projectArtifact,
                boolean hasExistingSourceRoot) {
            this.decideArgs = decideArgs;
            this.rawOutputDirectory = rawOutputDirectory;
            this.generatedSourcesDirectory = generatedSourcesDirectory;
            this.statusDirectory = statusDirectory;
            this.projectArtifact = projectArtifact;
            this.hasExistingSourceRoot = hasExistingSourceRoot;
        }
    }

    /**
     * Verifies the mojo has the fields needed by mvq; returns {@code null} if not compatible.
     */
    static MojoHandle inspect(Object mojo, boolean isTest) {
        if (mojo == null) {
            return null;
        }
        Class<?> cls = mojo.getClass();
        Field skipField = findField(cls, isTest ? "skip" : "skipMain");
        Field forkField = findField(cls, "fork");
        Field executableField = findField(cls, "executable");
        Field outputDirectoryField = findField(cls, "outputDirectory");
        Field compileSourceRootsField = findField(cls, "compileSourceRoots");

        if (!isBooleanField(skipField)
                || !isBooleanField(forkField)
                || executableField == null || executableField.getType() != String.class
                || outputDirectoryField == null || !File.class.isAssignableFrom(outputDirectoryField.getType())
                || compileSourceRootsField == null || !Collection.class.isAssignableFrom(compileSourceRootsField.getType())) {
            return null;
        }

        Field generatedSourcesField = findField(cls, isTest ? "generatedTestSourcesDirectory" : "generatedSourcesDirectory");
        if (generatedSourcesField != null && !File.class.isAssignableFrom(generatedSourcesField.getType())) {
            generatedSourcesField = null;
        }

        Field projectArtifactField = isTest ? null : findField(cls, "projectArtifact");
        if (projectArtifactField != null && !Artifact.class.isAssignableFrom(projectArtifactField.getType())) {
            projectArtifactField = null;
        }

        Field multiReleaseOutputField = isTest ? null : findField(cls, "multiReleaseOutput");
        if (!isBooleanField(multiReleaseOutputField)) {
            multiReleaseOutputField = null;
        }

        Field releaseField = findField(cls, "release");
        if (releaseField != null && releaseField.getType() != String.class) {
            releaseField = null;
        }

        Field useIncrementalCompilationField = findField(cls, "useIncrementalCompilation");
        if (!isBooleanField(useIncrementalCompilationField)) {
            useIncrementalCompilationField = null;
        }

        Field annotationProcessorPathsField = findField(cls, "annotationProcessorPaths");
        if (annotationProcessorPathsField != null && !Collection.class.isAssignableFrom(annotationProcessorPathsField.getType())) {
            annotationProcessorPathsField = null;
        }

        Field toolchainManagerField = findField(cls, "toolchainManager");
        if (toolchainManagerField != null && !ToolchainManager.class.isAssignableFrom(toolchainManagerField.getType())) {
            toolchainManagerField = null;
        }

        Field jdkToolchainField = findField(cls, "jdkToolchain");
        if (jdkToolchainField != null && !Map.class.isAssignableFrom(jdkToolchainField.getType())) {
            jdkToolchainField = null;
        }

        Field buildDirectoryField = findField(cls, "buildDirectory");
        if (buildDirectoryField != null && !File.class.isAssignableFrom(buildDirectoryField.getType())) {
            buildDirectoryField = null;
        }

        Field basedirField = findField(cls, "basedir");
        if (basedirField != null && !File.class.isAssignableFrom(basedirField.getType())) {
            basedirField = null;
        }

        return new MojoHandle(
                skipField,
                forkField,
                executableField,
                outputDirectoryField,
                compileSourceRootsField,
                generatedSourcesField,
                projectArtifactField,
                multiReleaseOutputField,
                releaseField,
                useIncrementalCompilationField,
                annotationProcessorPathsField,
                toolchainManagerField,
                jdkToolchainField,
                buildDirectoryField,
                basedirField);
    }

    static Facts collectFacts(
            MojoExecutionEvent event,
            MojoHandle h,
            boolean isTest,
            ToolchainManager fallbackToolchainManager) throws Exception {
        Object mojo = event.getMojo();
        MojoExecution exec = event.getExecution();
        MavenProject project = event.getProject();
        MavenSession session = event.getSession();

        List<String> kv = new ArrayList<String>(96);

        // goal, execution
        addKv(kv, "goal", nn(exec.getGoal()));
        addKv(kv, "execution", nn(exec.getExecutionId()));

        // project (basedir)
        File basedir = project != null ? project.getBasedir() : null;
        if (basedir == null && h.basedirField != null) {
            basedir = (File) h.basedirField.get(mojo);
        }
        if (basedir != null) {
            addKv(kv, "project", basedir.getAbsolutePath());
        }

        // pluginVersion & pluginArtifact
        MojoDescriptor mojoDesc = exec.getMojoDescriptor();
        PluginDescriptor pluginDesc = mojoDesc != null ? mojoDesc.getPluginDescriptor() : null;
        String pluginVersion = exec.getVersion();
        if ((pluginVersion == null || pluginVersion.isEmpty()) && pluginDesc != null) {
            pluginVersion = pluginDesc.getVersion();
        }
        addKv(kv, "pluginVersion", nn(pluginVersion));

        if (pluginDesc != null && pluginDesc.getArtifacts() != null) {
            for (Artifact a : pluginDesc.getArtifacts()) {
                if (a == null) {
                    continue;
                }
                String path = a.getFile() != null ? a.getFile().getAbsolutePath() : "";
                addKv(kv, "pluginArtifact",
                        nn(a.getGroupId()) + ":" + nn(a.getArtifactId()) + ":" + nn(a.getVersion()) + ":" + path);
            }
        }

        // output (effective output directory for javac)
        File rawOutputDir = (File) h.outputDirectoryField.get(mojo);
        File effectiveOutputDir = rawOutputDir;
        if (!isTest && rawOutputDir != null && h.multiReleaseOutputField != null && getBoolean(h.multiReleaseOutputField, mojo)) {
            String rel = h.releaseField != null ? (String) h.releaseField.get(mojo) : null;
            if (rel != null && !rel.isEmpty()) {
                effectiveOutputDir = new File(rawOutputDir, "META-INF/versions/" + rel);
            }
        }
        if (effectiveOutputDir != null) {
            addKv(kv, "output", effectiveOutputDir.getAbsolutePath());
        }

        // generated (may be absent)
        File generatedDir = h.generatedSourcesField != null ? (File) h.generatedSourcesField.get(mojo) : null;
        Path generatedNorm = null;
        if (generatedDir != null) {
            addKv(kv, "generated", generatedDir.getAbsolutePath());
            generatedNorm = generatedDir.toPath().toAbsolutePath().normalize();
        }

        // status (<build dir>/maven-status/maven-compiler-plugin/<goal>/<execution>)
        File buildDir = null;
        if (project != null) {
            Build build = project.getBuild();
            if (build != null && build.getDirectory() != null && !build.getDirectory().isEmpty()) {
                buildDir = new File(build.getDirectory());
            }
        }
        if (buildDir == null && h.buildDirectoryField != null) {
            buildDir = (File) h.buildDirectoryField.get(mojo);
        }
        File statusDir = null;
        if (buildDir != null) {
            String pluginArtId = pluginDesc != null && pluginDesc.getArtifactId() != null
                    ? pluginDesc.getArtifactId()
                    : exec.getArtifactId();
            String goalName = mojoDesc != null && mojoDesc.getGoal() != null
                    ? mojoDesc.getGoal()
                    : exec.getGoal();
            String relStatus = "maven-status" + File.separator
                    + pluginArtId + File.separator
                    + goalName + File.separator
                    + nn(exec.getExecutionId());
            statusDir = new File(buildDir, relStatus);
            addKv(kv, "status", statusDir.getAbsolutePath());
        }

        // src (without this mojo's generated dir)
        boolean hasExistingSourceRoot = false;
        Collection<?> rawRoots = (Collection<?>) h.compileSourceRootsField.get(mojo);
        if (rawRoots != null) {
            for (Object elem : rawRoots) {
                if (!(elem instanceof String)) {
                    continue;
                }
                String root = (String) elem;
                File rootFile = new File(root);
                if (rootFile.exists()) {
                    hasExistingSourceRoot = true;
                }
                if (generatedNorm != null) {
                    try {
                        Path rootNorm = Paths.get(root).toAbsolutePath().normalize();
                        if (rootNorm.equals(generatedNorm)) {
                            continue;
                        }
                    } catch (Exception ignored) {
                        if (rootFile.getAbsoluteFile().equals(generatedDir.getAbsoluteFile())) {
                            continue;
                        }
                    }
                }
                addKv(kv, "src", root);
            }
        }

        // cp (project compile or test classpath elements, in order)
        List<String> cpElems = null;
        if (project != null) {
            try {
                cpElems = isTest ? project.getTestClasspathElements() : project.getCompileClasspathElements();
            } catch (Exception ignored) {
                cpElems = null;
            }
        }
        if (cpElems == null) {
            Field cpField = findField(mojo.getClass(), isTest ? "testPath" : "compilePath");
            if (cpField != null) {
                Object val = cpField.get(mojo);
                if (val instanceof Collection<?>) {
                    cpElems = new ArrayList<String>();
                    for (Object o : (Collection<?>) val) {
                        if (o != null) {
                            cpElems.add(o.toString());
                        }
                    }
                }
            }
        }
        if (cpElems != null) {
            for (String cp : cpElems) {
                if (cp != null) {
                    addKv(kv, "cp", cp);
                }
            }
        }

        // depmgmt (only when annotationProcessorPaths is set)
        Collection<?> apPaths = h.annotationProcessorPathsField != null
                ? (Collection<?>) h.annotationProcessorPathsField.get(mojo)
                : null;
        if (apPaths != null && !apPaths.isEmpty() && project != null) {
            DependencyManagement dm = project.getDependencyManagement();
            if (dm != null && dm.getDependencies() != null) {
                for (Dependency d : dm.getDependencies()) {
                    if (d == null) {
                        continue;
                    }
                    String g = nn(d.getGroupId());
                    String a = nn(d.getArtifactId());
                    String v = nn(d.getVersion());
                    String c = d.getClassifier();
                    String coord = (c != null && !c.isEmpty())
                            ? (g + ":" + a + ":" + v + ":" + c)
                            : (g + ":" + a + ":" + v);
                    addKv(kv, "depmgmt", coord);
                }
            }
        }

        // toolchain (only if a jdk toolchain is active)
        Toolchain tc = resolveToolchain(mojo, h, session, fallbackToolchainManager);
        if (tc != null) {
            addKv(kv, "toolchain", tc.toString());
        }

        // cfg (reflective walk of entire mojo class hierarchy, deterministic order)
        List<String> cfgEntries = collectConfig(mojo);
        for (String entry : cfgEntries) {
            addKv(kv, "cfg", entry);
        }

        Artifact projectArtifact = null;
        if (h.projectArtifactField != null) {
            projectArtifact = (Artifact) h.projectArtifactField.get(mojo);
        }
        if (projectArtifact == null && project != null) {
            projectArtifact = project.getArtifact();
        }

        return new Facts(kv, rawOutputDir, generatedDir, statusDir, projectArtifact, hasExistingSourceRoot);
    }

    @SuppressWarnings("unchecked")
    private static Toolchain resolveToolchain(
            Object mojo,
            MojoHandle h,
            MavenSession session,
            ToolchainManager fallback) {
        if (session == null) {
            return null;
        }
        ToolchainManager tm = null;
        try {
            if (h.toolchainManagerField != null) {
                tm = (ToolchainManager) h.toolchainManagerField.get(mojo);
            }
        } catch (Exception ignored) {
            tm = null;
        }
        if (tm == null) {
            tm = fallback;
        }
        if (tm == null) {
            return null;
        }
        Toolchain tc = null;
        try {
            Map<String, String> req = h.jdkToolchainField != null
                    ? (Map<String, String>) h.jdkToolchainField.get(mojo)
                    : null;
            if (req != null) {
                List<Toolchain> tcs = tm.getToolchains(session, "jdk", req);
                if (tcs != null && !tcs.isEmpty()) {
                    tc = tcs.get(0);
                }
            }
            if (tc == null) {
                tc = tm.getToolchainFromBuildContext("jdk", session);
            }
        } catch (Exception ignored) {
            return null;
        }
        return tc;
    }

    static List<String> collectConfig(Object mojo) throws IllegalAccessException {
        Map<String, Field> fields = new TreeMap<String, Field>();
        for (Class<?> c = mojo.getClass(); c != null && c != Object.class; c = c.getSuperclass()) {
            Field[] declared = c.getDeclaredFields();
            Arrays.sort(declared, new Comparator<Field>() {
                @Override
                public int compare(Field a, Field b) {
                    return a.getName().compareTo(b.getName());
                }
            });
            for (Field f : declared) {
                int mods = f.getModifiers();
                if (Modifier.isStatic(mods) || f.isSynthetic()) {
                    continue;
                }
                if (isOmittedField(f)) {
                    continue;
                }
                String key = f.getName();
                if (fields.containsKey(key)) {
                    key = c.getSimpleName() + "." + key;
                }
                f.setAccessible(true);
                fields.put(key, f);
            }
        }

        List<String> out = new ArrayList<String>(fields.size());
        IdentityHashMap<Object, Boolean> visiting = new IdentityHashMap<Object, Boolean>();
        for (Map.Entry<String, Field> e : fields.entrySet()) {
            Field f = e.getValue();
            Object val = f.get(mojo);
            if (val == null) {
                continue;
            }
            if (isKnownOpaqueServiceType(val.getClass())) {
                continue;
            }
            emitValue(e.getKey(), val, out, visiting);
        }
        return out;
    }

    private static boolean isOmittedField(Field f) {
        String name = f.getName();
        if (DEDICATED_KEY_FIELDS.contains(name)) {
            return true;
        }
        String qualified = f.getDeclaringClass().getName() + "." + name;
        if (OMITTED_INTERNAL_FIELDS.contains(qualified)) {
            return true;
        }
        return isKnownOpaqueServiceType(f.getType());
    }

    private static boolean isKnownOpaqueServiceType(Class<?> cls) {
        if (cls == null || cls.isPrimitive() || cls == Object.class) {
            return false;
        }
        if (OPAQUE_SERVICE_TYPES.contains(cls.getName())) {
            return true;
        }
        for (Class<?> iface : cls.getInterfaces()) {
            if (isKnownOpaqueServiceType(iface)) {
                return true;
            }
        }
        return isKnownOpaqueServiceType(cls.getSuperclass());
    }

    private static String scalarValue(Object val) {
        if (val instanceof String) {
            return (String) val;
        }
        if (val instanceof Boolean || val instanceof Number || val instanceof Character) {
            return String.valueOf(val);
        }
        if (val instanceof Enum<?>) {
            return ((Enum<?>) val).name();
        }
        if (val instanceof File) {
            return ((File) val).getAbsolutePath();
        }
        if (val instanceof Path) {
            return ((Path) val).toAbsolutePath().normalize().toString();
        }
        if (val instanceof URI || val instanceof URL) {
            return val.toString();
        }
        return null;
    }

    private static void emitValue(
            String prefix,
            Object val,
            List<String> out,
            IdentityHashMap<Object, Boolean> visiting) throws IllegalAccessException {
        if (val == null) {
            out.add(prefix + "=<null>");
            return;
        }
        String scalar = scalarValue(val);
        if (scalar != null) {
            out.add(prefix + "=" + scalar);
            return;
        }
        Class<?> cls = val.getClass();
        if (cls.isArray()) {
            int len = Array.getLength(val);
            if (len == 0) {
                out.add(prefix + "=[]");
                return;
            }
            for (int i = 0; i < len; i++) {
                emitValue(prefix + "[" + i + "]", Array.get(val, i), out, visiting);
            }
            return;
        }
        if (val instanceof List<?>) {
            List<?> list = (List<?>) val;
            if (list.isEmpty()) {
                out.add(prefix + "=[]");
                return;
            }
            for (int i = 0; i < list.size(); i++) {
                emitValue(prefix + "[" + i + "]", list.get(i), out, visiting);
            }
            return;
        }
        if (val instanceof Set<?>) {
            Set<?> set = (Set<?>) val;
            if (set.isEmpty()) {
                out.add(prefix + "=[]");
                return;
            }
            emitSortedSet(prefix, set, out, visiting);
            return;
        }
        if (val instanceof Map<?, ?>) {
            Map<?, ?> map = (Map<?, ?>) val;
            if (map.isEmpty()) {
                out.add(prefix + "={}");
                return;
            }
            List<Map.Entry<String, Object>> sorted = new ArrayList<Map.Entry<String, Object>>(map.size());
            for (Map.Entry<?, ?> entry : map.entrySet()) {
                Object k = entry.getKey();
                String ks;
                if (k == null) {
                    ks = "<null>";
                } else {
                    String sk = scalarValue(k);
                    ks = sk != null ? sk : "<opaque:" + k.getClass().getName() + ">";
                }
                sorted.add(new java.util.AbstractMap.SimpleImmutableEntry<String, Object>(ks, entry.getValue()));
            }
            Collections.sort(sorted, new Comparator<Map.Entry<String, Object>>() {
                @Override
                public int compare(Map.Entry<String, Object> a, Map.Entry<String, Object> b) {
                    return a.getKey().compareTo(b.getKey());
                }
            });
            for (Map.Entry<String, Object> entry : sorted) {
                emitValue(prefix + "[" + entry.getKey() + "]", entry.getValue(), out, visiting);
            }
            return;
        }
        if (FLATTENED_MODEL_TYPES.contains(cls.getName())) {
            if (visiting.containsKey(val)) {
                out.add(prefix + "=<cycle:" + cls.getName() + ">");
                return;
            }
            visiting.put(val, Boolean.TRUE);
            try {
                Map<String, Field> subFields = new TreeMap<String, Field>();
                for (Class<?> c = cls; c != null && c != Object.class; c = c.getSuperclass()) {
                    for (Field f : c.getDeclaredFields()) {
                        int mods = f.getModifiers();
                        if (Modifier.isStatic(mods) || f.isSynthetic()) {
                            continue;
                        }
                        f.setAccessible(true);
                        if (!subFields.containsKey(f.getName())) {
                            subFields.put(f.getName(), f);
                        }
                    }
                }
                int beforeSize = out.size();
                for (Map.Entry<String, Field> sf : subFields.entrySet()) {
                    Object subVal = sf.getValue().get(val);
                    if (subVal == null) {
                        continue;
                    }
                    emitValue(prefix + "." + sf.getKey(), subVal, out, visiting);
                }
                if (out.size() == beforeSize) {
                    out.add(prefix + "={}");
                }
            } finally {
                visiting.remove(val);
            }
            return;
        }

        // Unrecognised type: report explicitly, never skip silently!
        out.add(prefix + "=<opaque:" + cls.getName() + ">");
    }

    private static void emitSortedSet(
            String prefix,
            Set<?> set,
            List<String> out,
            IdentityHashMap<Object, Boolean> visiting) throws IllegalAccessException {
        boolean allScalars = true;
        List<String> scalarElems = new ArrayList<String>(set.size());
        List<List<String>> rendered = new ArrayList<List<String>>(set.size());

        for (Object elem : set) {
            String s = elem == null ? null : scalarValue(elem);
            if (s != null) {
                scalarElems.add(s);
            } else {
                allScalars = false;
            }
            List<String> itemOut = new ArrayList<String>();
            emitValue("", elem, itemOut, visiting);
            rendered.add(itemOut);
        }

        if (allScalars) {
            Collections.sort(scalarElems);
            StringBuilder summary = new StringBuilder();
            summary.append(prefix).append("=[");
            for (int i = 0; i < scalarElems.size(); i++) {
                if (i > 0) {
                    summary.append(", ");
                }
                summary.append(scalarElems.get(i));
            }
            summary.append(']');
            out.add(summary.toString());
            for (int i = 0; i < scalarElems.size(); i++) {
                out.add(prefix + "[" + i + "]=" + scalarElems.get(i));
            }
            return;
        }

        Collections.sort(rendered, new Comparator<List<String>>() {
            @Override
            public int compare(List<String> a, List<String> b) {
                int n = Math.min(a.size(), b.size());
                for (int i = 0; i < n; i++) {
                    int c = a.get(i).compareTo(b.get(i));
                    if (c != 0) {
                        return c;
                    }
                }
                return Integer.compare(a.size(), b.size());
            }
        });

        for (int i = 0; i < rendered.size(); i++) {
            String elemPrefix = prefix + "[" + i + "]";
            for (String rel : rendered.get(i)) {
                out.add(elemPrefix + rel);
            }
        }
    }

    static Field findField(Class<?> cls, String name) {
        for (Class<?> c = cls; c != null && c != Object.class; c = c.getSuperclass()) {
            try {
                Field f = c.getDeclaredField(name);
                f.setAccessible(true);
                return f;
            } catch (NoSuchFieldException ignored) {
                // continue walking hierarchy
            }
        }
        return null;
    }

    static boolean isBooleanField(Field f) {
        return f != null && (f.getType() == boolean.class || f.getType() == Boolean.class);
    }

    static boolean getBoolean(Field f, Object target) throws IllegalAccessException {
        if (f.getType() == boolean.class) {
            return f.getBoolean(target);
        }
        Object v = f.get(target);
        return v instanceof Boolean && ((Boolean) v).booleanValue();
    }

    static void setBoolean(Field f, Object target, boolean value) throws IllegalAccessException {
        if (f.getType() == boolean.class) {
            f.setBoolean(target, value);
        } else {
            f.set(target, Boolean.valueOf(value));
        }
    }

    private static void addKv(List<String> list, String key, String value) {
        list.add(key);
        list.add(value);
    }

    private static String nn(String s) {
        return s == null ? "" : s;
    }
}
