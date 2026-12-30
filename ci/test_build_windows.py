"""Exercise the Windows build handoff with PowerShell and a mock CMake.

Run with PWSH=/path/to/pwsh python3 ci/test_build_windows.py.
No Windows compiler or OpenSSL installation is required.
"""
import json
import os
from pathlib import Path
import shutil
import shlex
import subprocess
import tempfile
import unittest


# Resolve against the caller's PATH before fixtures install isolated launchers.
PWSH = str(Path(shutil.which(os.environ.get('PWSH', 'pwsh')) or 'pwsh').resolve())

class WindowsBuildTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="windows build ")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.build = self.root / "build dir"
        self.build.mkdir()
        self.ssl = self.root / "OpenSSL installation"
        (self.ssl / "include/openssl").mkdir(parents=True)
        (self.ssl / "include/openssl/ssl.h").touch()
        (self.ssl / "lib").mkdir()
        for name in ("libssl", "libcrypto", "libssld", "libcryptod"):
            (self.ssl / f"lib/{name}.lib").touch()
        self.log = self.root / "calls.jsonl"
        mock = self.root / "cmake"
        mock.write_text("#!/usr/bin/env python3\n" + '''import json, os, sys
from pathlib import Path
with open(os.environ['BUILD_LOG'], 'a') as f:
    f.write(json.dumps({'args':sys.argv[1:], 'env':{k:v for k,v in os.environ.items() if k.startswith('OPENSSL_')}})+'\\n')
if 'external-openssl' in sys.argv and os.environ.get('CREATE_SSL'):
    Path(os.environ['CREATE_SSL']).touch()
sys.exit(int(os.environ.get('FAIL_CODE','0')))
''')
        mock.chmod(0o755)
        self.env = dict(os.environ, PATH=str(self.root) + os.pathsep + os.environ['PATH'],
                        BUILD_LOG=str(self.log), OPENSSL_LIBS='inherited')
        self.values = {'SCYLLA_OPENSSL_ENABLED': 'ON', 'OPENSSL_INCLUDE_DIR': str(self.ssl / 'include')}
        for kind in ('SSL', 'CRYPTO'):
            for suffix, ending in (('_DEBUG', 'd'), ('_RELEASE', '')):
                self.values[f'OPENSSL_{kind}_LIBRARY{suffix}'] = str(self.ssl / f'lib/lib{kind.lower()}{ending}.lib')

    def run_helper(self, configuration='Release', code=0, list_tests=False):
        (self.build / 'CMakeCache.txt').write_text('\n'.join(
            f'{k}:{"STRING" if i % 2 else "PATH"}={v}' for i, (k, v) in enumerate(self.values.items())))
        result = subprocess.run([PWSH,
                                 '-NoProfile', '-File', str(Path(__file__).resolve().parents[1] / 'cmake/Build-Windows.ps1'),
                                 '-BuildDirectory', str(self.build), '-Configuration', configuration,
                                 '-Targets', 'first;second target'] + (['-ListIntegrationTests'] if list_tests else []), env=self.env, capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, code, result.stdout + result.stderr)
        return [json.loads(line) for line in self.log.read_text().splitlines()] if self.log.exists() else []

    def test_configuration_and_arguments(self):
        for configuration, libs in [('Release', 'libssl:libcrypto'), ('Debug', 'libssld:libcryptod')]:
            with self.subTest(configuration=configuration):
                calls = self.run_helper(configuration)
                self.assertEqual(calls[-1]['env']['OPENSSL_LIBS'], libs)
                self.assertEqual(calls[-1]['args'], ['--build', str(self.build), '--config', configuration,
                                                    '--target', 'first', 'second target'])

    def test_configuration_fallback(self):
        for requested, missing, expected in [('Debug', '_DEBUG', 'libssl:libcrypto'),
                                              ('Release', '_RELEASE', 'libssld:libcryptod')]:
            with self.subTest(requested=requested):
                original = dict(self.values)
                for key in list(self.values):
                    if key.endswith(missing):
                        self.values[key] = key + '-NOTFOUND'
                calls = self.run_helper(requested)
                self.assertEqual(calls[-1]['env']['OPENSSL_LIBS'], expected)
                self.values = original

    def test_listing_follows_successful_build(self):
        release = self.build / 'Release'
        release.mkdir()
        executable = release / 'cassandra-integration-tests.exe'
        executable.write_text('#!/bin/sh\necho "$1" > "' + str(self.root / 'listed') + '"\nexit 0\n')
        executable.chmod(0o755)
        self.env['FAIL_CODE'] = '31'
        self.run_helper(code=31, list_tests=True)
        self.assertFalse((self.root / 'listed').exists())
        self.env['FAIL_CODE'] = '0'
        self.run_helper(list_tests=True)
        self.assertEqual((self.root / 'listed').read_text().strip(), '--gtest_list_tests')
        executable.write_text('#!/bin/sh\nexit 29\n')
        self.run_helper(code=29, list_tests=True)

    def test_make_windows_listing_launcher(self):
        (self.root / 'pwsh').symlink_to(PWSH)
        self.values = {'SCYLLA_OPENSSL_ENABLED': 'OFF'}
        self.run_helper()
        release = self.build / 'Release'
        release.mkdir()
        executable = release / 'cassandra-integration-tests.exe'
        executable.write_text('#!/bin/sh\necho listed > "' + str(self.root / 'listed') + '"\nexit 0\n')
        executable.chmod(0o755)
        command = [shutil.which('make'), '-o', 'build-static-driver', 'build-static-integration-test-bin',
                   'OS=Windows_NT', f'STATIC_BUILD_DIR={self.build}']
        self.env['FAIL_CODE'] = '31'
        failed = subprocess.run(command, cwd=Path(__file__).resolve().parents[1], env=self.env,
                                capture_output=True, text=True, timeout=30)
        self.assertNotEqual(failed.returncode, 0, failed.stdout + failed.stderr)
        self.assertFalse((self.root / 'listed').exists())
        self.env['FAIL_CODE'] = '0'
        completed = subprocess.run(command, cwd=Path(__file__).resolve().parents[1], env=self.env,
                                   capture_output=True, text=True, timeout=30)
        self.assertEqual(completed.returncode, 0, completed.stdout + completed.stderr)
        self.assertTrue((self.root / 'listed').exists())

    def test_selected_dependency_metadata(self):
        self.values['SCYLLA_OPENSSL_VERSION'] = '3.0.0'
        self.run_helper()
        metadata = (self.build / 'openssl-pkgconfig/Release/openssl.pc').read_text()
        self.assertIn('Version: 3.0.0', metadata)
        self.assertIn('-llibssl', metadata)
        self.assertIn('-llibcrypto', metadata)
        environment = dict(os.environ, PKG_CONFIG_PATH=str(self.build / 'openssl-pkgconfig/Release'), PKG_CONFIG_LIBDIR='')
        flags = subprocess.check_output(['pkg-config', '--libs', '--cflags', 'openssl'],
                                        env=environment, text=True, timeout=15)
        tokens = shlex.split(flags)
        self.assertIn('-L' + str(self.ssl / 'lib'), tokens)
        self.assertIn('-llibssl', tokens)
        self.assertIn('-llibcrypto', tokens)
        self.assertIn('-I' + str(self.ssl / 'include'), tokens)

    def test_windows_metadata_findpkgconfig_and_debug_recursion(self):
        self.run_helper(configuration='Debug')
        helper = Path(__file__).resolve().parents[1] / 'cmake/Build-Windows.ps1'
        # Supply Windows-shaped validated directories at the metadata boundary.
        harness = self.root / 'metadata.ps1'
        harness.write_text(helper.read_text().replace('        $metadataDirectory =',
            "        $libDirectory = 'C:\\Program Files\\OpenSSL\\lib'; $include = 'C:\\Program Files\\OpenSSL\\include'\n        $metadataDirectory =", 1))
        subprocess.run([PWSH, '-NoProfile', '-File', str(harness), '-BuildDirectory', str(self.build),
                        '-Configuration', 'Debug'], env=self.env, check=True, timeout=30)
        metadata = self.build / 'openssl-pkgconfig/Debug/openssl.pc'
        self.assertIn('C:/Program Files/OpenSSL/lib', metadata.read_text())
        self.assertIn('C:/Program Files/OpenSSL/include', metadata.read_text())
        calls = self.root / 'recursive.jsonl'
        recursive = self.root / 'recursive-make'
        recursive.write_text('#!/usr/bin/python3\nimport json,sys\nwith open(' + repr(str(calls)) +
                             ',"a") as f: f.write(json.dumps(sys.argv[1:])+"\\n")\n')
        recursive.chmod(0o755)
        recursed = subprocess.run([shutil.which('make'), '-o', 'build-package', '-o', '.windows-setup-wix',
                        'test-package-msi', 'OS=Windows_NT', 'CMAKE_BUILD_TYPE=Debug', f'MAKE={shlex.quote(str(recursive))}'],
                       cwd=helper.parents[1], env=self.env, capture_output=True, text=True, timeout=15)
        self.assertEqual(recursed.returncode, 0, recursed.stdout + recursed.stderr)
        arguments = [json.loads(line) for line in calls.read_text().splitlines()]
        self.assertTrue(arguments)
        for invocation in arguments:
            self.assertIn('BUILD_TYPE=Debug', invocation)
        configuration = next(arg.split('=', 1)[1] for arg in arguments[0] if arg.startswith('BUILD_TYPE='))
        project = self.root / 'pkgconfig'
        project.mkdir()
        (project / 'CMakeLists.txt').write_text('cmake_minimum_required(VERSION 3.15)\nproject(metadata NONE)\n'
            'find_package(PkgConfig REQUIRED)\npkg_check_modules(SSL REQUIRED openssl)\n'
            'if(NOT SSL_LIBRARY_DIRS STREQUAL "C:/Program Files/OpenSSL/lib")\nmessage(FATAL_ERROR "wrong library directory")\nendif()\n')
        environment = dict(os.environ, PKG_CONFIG_PATH=str(self.build / f'openssl-pkgconfig/{configuration}'), PKG_CONFIG_LIBDIR='')
        result = subprocess.run(['cmake', '-S', str(project), '-B', str(project / 'build')],
                                env=environment, capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_static_finder_matches_msvc_runtime(self):
        finder = Path(__file__).resolve().parents[1] / 'cmake/FindOPENSSL.cmake'
        for runtime in ('MD', 'MT'):
            directory = self.ssl / f'lib/VC/x64/{runtime}'
            directory.mkdir(parents=True)
            for name in ('libssl', 'libcrypto'):
                (directory / f'{name}.lib').touch()
        project = self.root / 'finder'
        project.mkdir()
        (project / 'CMakeLists.txt').write_text('cmake_minimum_required(VERSION 3.15)\nproject(finder NONE)\n'
            'set(WIN32 TRUE)\nset(UNIX FALSE)\nset(MSVC TRUE)\nset(CMAKE_SIZEOF_VOID_P 8)\n'
            'set(CMAKE_FIND_LIBRARY_PREFIXES "")\nset(CMAKE_FIND_LIBRARY_SUFFIXES .lib)\n'
            'set(OPENSSL_USE_STATIC_LIBS ON)\n' + f'include("{finder}")\n' +
            'foreach(kind SSL CRYPTO)\nif(NOT OPENSSL_${kind}_LIBRARY MATCHES "/${EXPECTED_RUNTIME}/")\n'
            'message(FATAL_ERROR "wrong CRT: ${OPENSSL_${kind}_LIBRARY}")\nendif()\nendforeach()\n')
        for runtime, static in [('MD', 'OFF'), ('MT', 'ON')]:
            result = subprocess.run(['cmake', '-S', str(project), '-B', str(project / runtime),
                                     f'-DOPENSSL_ROOT_DIR={self.ssl}', f'-DOPENSSL_MSVC_STATIC_RT={static}',
                                     f'-DEXPECTED_RUNTIME={runtime}'], capture_output=True, text=True, timeout=30)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_effective_setting_overrides_cached_option(self):
        self.values.update(CASS_USE_OPENSSL='OFF', SCYLLA_OPENSSL_ENABLED='ON')
        self.assertEqual(self.run_helper()[-1]['env']['OPENSSL_LIBS'], 'libssl:libcrypto')
        self.values.update(CASS_USE_OPENSSL='ON', SCYLLA_OPENSSL_ENABLED='OFF')
        self.assertEqual(self.run_helper()[-1]['env'], {})
        self.log.unlink()
        del self.values['SCYLLA_OPENSSL_ENABLED']
        self.assertEqual(self.run_helper(code=1), [])

    def test_disabled_clears_inherited_environment(self):
        self.values = {'SCYLLA_OPENSSL_ENABLED': 'OFF', 'SCYLLA_OPENSSL_EXTERNAL_PROJECT': 'ON'}
        self.assertEqual(self.run_helper()[0]['env'], {})

    def test_external_build_precedes_validation(self):
        library = self.ssl / 'lib/libssl.lib'
        library.unlink()
        self.values.update(SCYLLA_OPENSSL_EXTERNAL_PROJECT='ON', SCYLLA_OPENSSL_EXTERNAL_TARGET='external-openssl')
        self.values['OPENSSL_LIBRARIES'] = ';'.join(str(self.ssl / f'lib/{name}.lib') for name in ('libcrypto', 'libssl'))
        self.env['CREATE_SSL'] = str(library)
        calls = self.run_helper()
        self.assertEqual(calls[0]['args'][-1], 'external-openssl')
        self.assertEqual(len(calls), 2)

    def test_failure_status(self):
        self.env['FAIL_CODE'] = '37'
        self.run_helper(code=37)

    def test_external_failure_status(self):
        self.values.update(SCYLLA_OPENSSL_EXTERNAL_PROJECT='ON', SCYLLA_OPENSSL_EXTERNAL_TARGET='external-openssl')
        self.env['FAIL_CODE'] = '23'
        self.assertEqual(len(self.run_helper(code=23)), 1)

    def test_missing_and_notfound(self):
        for value in ('missing.lib', 'SSL-NOTFOUND'):
            with self.subTest(value=value):
                self.values['OPENSSL_SSL_LIBRARY_RELEASE'] = value
                if value.endswith('-NOTFOUND'):
                    self.values['OPENSSL_SSL_LIBRARY_DEBUG'] = value
                self.assertEqual(self.run_helper(code=1), [])

    def test_ambiguous_external_fallback(self):
        self.values = {'SCYLLA_OPENSSL_ENABLED': 'ON', 'OPENSSL_INCLUDE_DIR': str(self.ssl / 'include'),
                       'SCYLLA_OPENSSL_EXTERNAL_PROJECT': 'ON', 'SCYLLA_OPENSSL_EXTERNAL_TARGET': 'external-openssl'}
        self.assertEqual(self.run_helper(code=1)[0]['args'][-1], 'external-openssl')

    def test_environment_restored(self):
        self.run_helper()
        harness = self.root / 'restore.ps1'
        harness.write_text("param($Helper, $BuildDirectory)\n"
                           "$env:OPENSSL_LIBS = 'sentinel'\n"
                           "& $Helper -BuildDirectory $BuildDirectory -Configuration Release\n"
                           "if ($env:OPENSSL_LIBS -ne 'sentinel') { throw 'Environment leaked' }\n")
        subprocess.run([PWSH,
                        '-NoProfile', '-File', str(harness),
                        str(Path(__file__).resolve().parents[1] / 'cmake/Build-Windows.ps1'),
                        str(self.build)], env=self.env, check=True, timeout=30)

    def test_current_finder_cache_keys(self):
        self.values = {k.replace('OPENSSL_SSL_LIBRARY', 'SSL_EAY').replace('OPENSSL_CRYPTO_LIBRARY', 'LIB_EAY'): v
                       for k, v in self.values.items()}
        self.assertEqual(self.run_helper()[0]['env']['OPENSSL_LIBS'], 'libssl:libcrypto')

    def test_unselected_recursive_pair_is_external_only(self):
        for library in (self.ssl / 'lib').glob('*.lib'):
            library.unlink()
        foreign = self.ssl / 'lib/VC/x86/MT'
        foreign.mkdir(parents=True)
        for name in ('libssl', 'libcrypto'):
            (foreign / f'{name}.lib').touch()
        self.values = {'SCYLLA_OPENSSL_ENABLED': 'ON', 'OPENSSL_INCLUDE_DIR': str(self.ssl / 'include'),
                       'OPENSSL_SSL_LIBRARY_RELEASE': 'SSL-NOTFOUND',
                       'OPENSSL_CRYPTO_LIBRARY_RELEASE': 'CRYPTO-NOTFOUND'}
        self.assertEqual(self.run_helper(code=1), [])
        self.values['OPENSSL_LIBRARIES'] = ';'.join(str(foreign / f'{name}.lib') for name in ('libssl', 'libcrypto'))
        self.assertEqual(self.run_helper()[-1]['env']['OPENSSL_LIB_DIR'], str(foreign))
        del self.values['OPENSSL_LIBRARIES']
        self.values.update(SCYLLA_OPENSSL_EXTERNAL_PROJECT='ON', SCYLLA_OPENSSL_EXTERNAL_TARGET='external-openssl')
        calls = self.run_helper()
        self.assertEqual(calls[-2]['args'][-1], 'external-openssl')
        self.assertEqual(calls[-1]['env']['OPENSSL_LIB_DIR'], str(foreign))

    def test_external_exact_pair(self):
        self.values = {'SCYLLA_OPENSSL_ENABLED': 'ON', 'OPENSSL_INCLUDE_DIR': str(self.ssl / 'include'),
                       'SCYLLA_OPENSSL_EXTERNAL_PROJECT': 'ON',
                       'SCYLLA_OPENSSL_EXTERNAL_TARGET': 'external-openssl',
                       'SSL_EAY_RELEASE': 'SSL_EAY_RELEASE-NOTFOUND',
                       'OPENSSL_LIBRARIES': ';'.join(str(self.ssl / f'lib/{name}.lib') for name in ('libcrypto', 'libssl'))}
        self.assertEqual(self.run_helper()[-1]['env']['OPENSSL_LIBS'], 'libssl:libcrypto')

class SmokeRunnerTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix='smoke runner ')
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.log = self.root / 'calls.jsonl'
        self.env = dict(os.environ, PATH=str(self.root), SMOKE_LOG=str(self.log))
        for name in ('bash', 'uname'):
            (self.root / name).symlink_to(shutil.which(name))
        for name in ('docker', 'sudo', 'scylla-cpp-driver-smoke-test', 'scylla-cpp-driver-smoke-test-static'):
            mock = self.root / name
            mock.write_text('#!/usr/bin/python3\n' + '''import json, os, sys
from pathlib import Path
name = Path(sys.argv[0]).name
if name == 'sudo':
    os.execvp(sys.argv[1], sys.argv[1:])
with open(os.environ['SMOKE_LOG'], 'a') as f:
    f.write(json.dumps([name] + sys.argv[1:]) + '\\n')
if name == 'docker':
    if os.environ.get('NO_DOCKER'):
        sys.exit(1)
    if 'up' in sys.argv:
        sys.exit(int(os.environ.get('START_FAIL', '0')))
else:
    if name == 'scylla-cpp-driver-smoke-test':
        sys.exit(int(os.environ.get('SMOKE_FAIL', '0')))
''')
            mock.chmod(0o755)

    def run_recipe(self, dynamic, static, skip=True, success=True):
        if self.log.exists():
            self.log.unlink()
        result = subprocess.run([shutil.which('make'), '-C', str(Path(__file__).resolve().parents[1] / 'packaging/smoke-test-app'),
                                 'test-app-package', f'SCYLLA_SMOKE_BUILD_DYNAMIC={dynamic}',
                                 f'SCYLLA_SMOKE_BUILD_STATIC={static}', 'SCYLLA_HOST=example-host',
                                 f'SKIP_DOCKER_COMPOSE={"1" if skip else ""}'], env=self.env,
                                capture_output=True, text=True, timeout=15)
        self.assertEqual(result.returncode == 0, success, result.stdout + result.stderr)
        self.recipe_result = result
        return [json.loads(line) for line in self.log.read_text().splitlines()] if self.log.exists() else []

    def test_modes_and_setup_order(self):
        for skip in (True, False):
            for dynamic, static in [('ON', 'OFF'), ('OFF', 'ON'), ('ON', 'ON')]:
                with self.subTest(skip=skip, dynamic=dynamic, static=static):
                    calls = self.run_recipe(dynamic, static, skip)
                    smoke = [call for call in calls if call[0].startswith('scylla-')]
                    expected = (['scylla-cpp-driver-smoke-test'] if dynamic == 'ON' else [])
                    if static == 'ON':
                        expected.append('scylla-cpp-driver-smoke-test-static')
                    self.assertEqual(smoke, [[name, 'example-host'] for name in expected])
                    if skip:
                        self.assertEqual(calls, smoke)
                    else:
                        up = next(i for i, call in enumerate(calls) if 'up' in call)
                        self.assertLess(up, calls.index(smoke[0]))
                        self.assertIn('down', calls[-1])

    def test_failure_and_cleanup(self):
        self.env['SMOKE_FAIL'] = '41'
        for skip in (True, False):
            calls = self.run_recipe('ON', 'ON', skip, success=False)
            self.assertFalse(any(call[0].endswith('-static') for call in calls))
            if not skip:
                self.assertIn('down', calls[-1])
        self.env.pop('SMOKE_FAIL')
        self.env['START_FAIL'] = '42'
        calls = self.run_recipe('ON', 'ON', skip=False, success=False)
        self.assertFalse(any(call[0].startswith('scylla-') for call in calls))
        self.assertIn('down', calls[-1])

    def test_missing_tools_and_empty_mode(self):
        self.env['NO_DOCKER'] = '1'
        calls = self.run_recipe('ON', 'ON', skip=False, success=False)
        self.assertFalse(any(call[0].startswith('scylla-') for call in calls))
        self.assertEqual(self.run_recipe('OFF', 'OFF', success=False), [])

    def test_missing_binary_reports_before_compose(self):
        for dynamic, static, missing in [('ON', 'OFF', 'scylla-cpp-driver-smoke-test'),
                                          ('OFF', 'ON', 'scylla-cpp-driver-smoke-test-static'),
                                          ('ON', 'ON', 'scylla-cpp-driver-smoke-test-static')]:
            with self.subTest(dynamic=dynamic, static=static):
                binary = self.root / missing
                contents = binary.read_bytes()
                binary.unlink()
                try:
                    self.assertEqual(self.run_recipe(dynamic, static, skip=False, success=False), [])
                    self.assertIn(missing + ' not found in PATH', self.recipe_result.stderr)
                    self.assertNotIn('not found in PATH', self.recipe_result.stdout)
                finally:
                    binary.write_bytes(contents)
                    binary.chmod(0o755)

    def test_msvc_static_link_library_arguments(self):
        source = self.root / 'packaging/smoke-test-app'
        (source / 'src').mkdir(parents=True)
        (self.root / 'LICENSE').write_text('Fixture license\n')
        shutil.copy(Path(__file__).resolve().parents[1] / 'packaging/smoke-test-app/CMakeLists.txt', source)
        (source / 'src/smoke_test.c').write_text('int fixture_driver(void); int main(void){return fixture_driver();}\n')
        for name in ('fixture_driver', 'fixture_dependency'):
            (self.root / f'{name}.lib').touch()
        (self.root / 'scylladb_static.pc').write_text('Name: Fixture\nDescription: MSVC link fixture\n'
            f'Version: 1.0.0\nLibs: -L"{self.root}" -lfixture_driver -lfixture_dependency\n')
        # Generate real Windows/MSVC CMake rules without claiming compiler/ABI execution.
        toolchain = self.root / 'msvc.cmake'
        toolchain.write_text('set(CMAKE_SYSTEM_NAME Windows)\nset(CMAKE_C_COMPILER /usr/bin/true)\n'
            'set(CMAKE_C_COMPILER_ID MSVC)\nset(CMAKE_C_COMPILER_VERSION 19.40)\n'
            'set(CMAKE_C_COMPILER_ID_RUN TRUE)\nset(CMAKE_C_COMPILER_FORCED TRUE)\n'
            'set(CMAKE_C_COMPILER_WORKS TRUE)\nset(CMAKE_C_COMPILER_ARCHITECTURE_ID x64)\n'
            'set(CMAKE_LINKER /usr/bin/true)\nset(CMAKE_RC_COMPILER /usr/bin/true)\nset(CMAKE_MT /usr/bin/true)\n')
        environment = dict(os.environ, PKG_CONFIG_PATH=str(self.root), PKG_CONFIG_LIBDIR='')
        build = self.root / 'build'
        result = subprocess.run(['cmake', '-S', str(source), '-B', str(build),
                                 f'-DCMAKE_TOOLCHAIN_FILE={toolchain}', '-DSCYLLA_SMOKE_BUILD_STATIC=ON'],
                                env=environment, capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        link = (build / 'CMakeFiles/scylla-cpp-driver-smoke-test-static.dir/link.txt').read_text()
        self.assertIn('fixture_driver.lib', link)
        self.assertIn('fixture_dependency.lib', link)
        self.assertLess(link.index('fixture_driver.lib'), link.index('fixture_dependency.lib'))
        self.assertNotIn('-lfixture', link)
        self.assertNotIn('/lfixture', link)

    def test_static_metadata_search_isolation(self):
        from check_smoke_modes import static_metadata_environment
        driver = self.root / 'driver'
        dependency = self.root / 'custom dependency'
        default = self.root / 'default metadata'
        for directory in (driver, dependency, default):
            directory.mkdir()
        (driver / 'scylladb_static.pc').write_text('Name: Static\nDescription: static\nVersion: 1\nRequires.private: custom\nLibs: -lscylladb_static\n')
        (default / 'scylladb.pc').write_text('Name: Shared\nDescription: shared\nVersion: 1\nLibs: -lscylladb\n')
        (dependency / 'custom.pc').write_text('Name: Custom\nDescription: dependency\nVersion: 1\nLibs: -L"${pcfiledir}/lib" -lcustom\n')
        for relative in (False, True):
            with self.subTest(relative=relative):
                paths = [os.path.relpath(path) if relative else str(path) for path in (driver, dependency)]
                environment = dict(os.environ, PKG_CONFIG_PATH=os.pathsep.join(paths),
                                   PKG_CONFIG_LIBDIR=os.path.relpath(default) if relative else str(default))
                self.assertEqual(subprocess.run(['pkg-config', '--exists', 'scylladb'], env=environment, timeout=15).returncode, 0)
                isolated = static_metadata_environment(environment, self.root / f'isolated-{relative}')
                flags = subprocess.check_output(['pkg-config', '--libs', '--static', 'scylladb_static'],
                                                env=isolated, text=True, timeout=15)
                self.assertIn('-lcustom', flags)
                self.assertIn(str(dependency).replace(' ', '\\ '), flags)
                self.assertNotIn('-lscylladb ', flags)

    def test_dmg_attach_uses_finite_acceptance(self):
        fixture_root = Path(tempfile.mkdtemp(prefix='dmg-'))
        self.addCleanup(shutil.rmtree, fixture_root)
        fixture = fixture_root / 'packaging/smoke-test-app'
        fixture.mkdir(parents=True)
        source = Path(__file__).resolve().parents[1] / 'packaging/smoke-test-app/Makefile'
        shutil.copy(source, fixture / 'Makefile')
        packages = fixture_root / 'build'
        packages.mkdir()
        (packages / 'scylla_cpp_driver-dev_1.dmg').touch()
        (packages / 'scylla_cpp_driver_1.dmg').touch()
        (fixture / 'build').mkdir()
        (fixture / 'build/scylla-cpp-driver-smoke-app-1.dmg').touch()
        for name in ('mktemp', 'rm'):
            (self.root / name).symlink_to(shutil.which(name))
        (self.root / 'sudo').write_text('#!/bin/sh\nexit 0\n')
        (self.root / 'hdiutil').write_text('#!/usr/bin/python3\n' +
            'import os,sys,json\n' +
            'with open(os.environ["SMOKE_LOG"],"a") as f:\n' +
            ' f.write(json.dumps([sys.argv[1],sys.stdin.read() if sys.argv[1]=="attach" else ""])+"\\n")\n' +
            'sys.exit(int(os.environ.get("ATTACH_FAIL","0")) if sys.argv[1]=="attach" else 0)\n')
        (self.root / 'hdiutil').chmod(0o755)
        for target in ('install-driver-dev-dmg', 'install-driver-dmg', 'install-app-dmg'):
            for failed in (False, True):
                with self.subTest(target=target, failed=failed):
                    if self.log.exists():
                        self.log.unlink()
                    environment = dict(self.env, ATTACH_FAIL='1' if failed else '0')
                    result = subprocess.run([shutil.which('make'), '-C', str(fixture), target, 'OS_TYPE=macos'],
                                            env=environment, capture_output=True, text=True, timeout=15)
                    self.assertEqual(result.returncode != 0, failed, result.stdout + result.stderr)
                    calls = [json.loads(line) for line in self.log.read_text().splitlines()]
                    self.assertEqual(calls[0], ['attach', 'Y\n'])
                    self.assertEqual(len(calls), 1 if failed else 2)
                    if not failed:
                        self.assertEqual(calls[-1][0], 'detach')

    def test_outer_windows_package_failure_stops(self):
        with tempfile.NamedTemporaryFile(mode='w', prefix='mock-make-', delete=False) as mock:
            mock.write('#!/bin/sh\ncase "$*" in *test-app-package*) exit 37;; esac\nexit 0\n')
            mock_path = Path(mock.name)
        self.addCleanup(mock_path.unlink)
        mock_path.chmod(0o755)
        result = subprocess.run([shutil.which('make'), '-o', '.windows-setup-wix', '-o', 'build-package',
                                 'test-package-msi', 'OS=Windows_NT', f'MAKE={mock_path}'],
                                cwd=Path(__file__).resolve().parents[1], env=self.env,
                                capture_output=True, text=True, timeout=15)
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn('completed successfully', result.stdout)

    def test_windows_startup_probe_and_external_cluster(self):
        for name in ('pwsh', 'pwsh.exe'):
            (self.root / name).symlink_to(PWSH)
        install = self.root / 'installed app'
        (install / 'bin').mkdir(parents=True)
        for name in ('scylla-cpp-driver-smoke-test', 'scylla-cpp-driver-smoke-test-static'):
            executable = install / f'bin/{name}.exe'
            executable.write_text('#!/usr/bin/python3\n' +
                'import json,os,sys,time\n' +
                'with open(os.environ["SMOKE_LOG"],"a") as f: f.write(json.dumps(sys.argv[1:])+"\\n")\n' +
                'assert os.environ["PATH"].split(os.pathsep)[0] == os.environ["EXPECTED_DRIVER_BIN"]\n' +
                'time.sleep(int(os.environ.get("PROBE_SLEEP","0")))\n' +
                'print(os.environ.get("PROBE_MESSAGE","Failed to connect to cluster"),file=sys.stderr)\n' +
                'sys.exit(int(os.environ.get("PROBE_EXIT","1")))\n')
            executable.chmod(0o755)
        driver = self.root / 'installed driver'
        (driver / 'bin').mkdir(parents=True)
        self.env['EXPECTED_DRIVER_BIN'] = str(driver / 'bin')
        command = [shutil.which('make'), '-C', str(Path(__file__).resolve().parents[1] / 'packaging/smoke-test-app'),
                   'test-app-package', 'OS=Windows_NT', 'SKIP_DOCKER_COMPOSE=1',
                   'SCYLLA_SMOKE_BUILD_DYNAMIC=ON', 'SCYLLA_SMOKE_BUILD_STATIC=ON',
                   f'SMOKE_TEST_INSTALL_PATH={install}', f'DRIVER_INSTALL_PATH={driver}', 'SCYLLA_HOST=external-host']
        for extra, environment, expected in [
                ([], {'PROBE_EXIT': '0'}, True),
                ([], {'PROBE_EXIT': '37'}, False),
                (['SCYLLA_SMOKE_STARTUP_ONLY=ON'], {}, True),
                (['SCYLLA_SMOKE_STARTUP_ONLY=ON'], {'PROBE_EXIT': '0'}, False),
                (['SCYLLA_SMOKE_STARTUP_ONLY=ON'], {'PROBE_EXIT': '37'}, False),
                (['SCYLLA_SMOKE_STARTUP_ONLY=ON'], {'PROBE_MESSAGE': 'Missing DLL'}, False),
                (['SCYLLA_SMOKE_STARTUP_ONLY=ON'], {'PROBE_SLEEP': '30'}, False)]:
            with self.subTest(extra=extra, environment=environment):
                if self.log.exists():
                    self.log.unlink()
                result = subprocess.run(command + extra, env=dict(self.env, **environment),
                                        capture_output=True, text=True, timeout=30)
                self.assertEqual(result.returncode == 0, expected, result.stdout + result.stderr)
                calls = [json.loads(line) for line in self.log.read_text().splitlines()]
                self.assertEqual(calls, [['invalid host name' if extra else 'external-host']] * (2 if expected else 1))
                if environment.get('PROBE_EXIT') in ('0', '37') and not expected:
                    self.assertIn('exit ' + environment['PROBE_EXIT'], result.stdout + result.stderr)
        (install / 'bin/scylla-cpp-driver-smoke-test.exe').unlink()
        result = subprocess.run(command + ['SCYLLA_SMOKE_STARTUP_ONLY=ON'], env=self.env,
                                capture_output=True, text=True, timeout=15)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('Smoke-test binary not found', result.stderr)

    def test_positional_static_link_metadata(self):
        source = self.root / 'packaging/smoke-test-app'
        (source / 'src').mkdir(parents=True)
        (self.root / 'LICENSE').write_text('Fixture license\n')
        shutil.copy(Path(__file__).resolve().parents[1] / 'packaging/smoke-test-app/CMakeLists.txt', source)
        (source / 'src/smoke_test.c').write_text('int entry(void); int mode(void); int main(void) {return entry()+mode();}\n')
        for name, code in {'entry': 'int next(void); int entry(void){return next();}',
                           'next': 'int last(void); int next(void){return last();}',
                           'last': 'int last(void){return 0;}', 'mode': 'int mode(void){return 0;}'}.items():
            unit = self.root / f'{name}.c'
            unit.write_text(code)
            subprocess.run(['cc', '-c', str(unit), '-o', str(self.root / f'{name}.o')], check=True, timeout=15)
        for name, objects in [('a', ['entry', 'last']), ('b', ['next']), ('mode', ['mode'])]:
            subprocess.run(['ar', 'rcs', str(self.root / f'lib{name}.a')] +
                           [str(self.root / f'{obj}.o') for obj in objects], check=True, timeout=15)
        # Moving -Bstatic after -lmode exposes this invalid shared candidate.
        (self.root / 'libmode.so').write_text('not a shared library')
        metadata = self.root / 'scylladb_static.pc'
        flags = '-Wl,--start-group -la -lb -Wl,--end-group -Wl,-Bstatic -lmode -Wl,-Bdynamic'
        header = f'Name: Fixture\nDescription: positional link fixture\nVersion: 1.0.0\nLibs: -L"{self.root}" '
        metadata.write_text(header + flags + '\n')
        environment = dict(os.environ, PKG_CONFIG_PATH=str(self.root), PKG_CONFIG_LIBDIR='')
        build = self.root / 'build'
        configure = ['cmake', '-S', str(source), '-B', str(build), '-DSCYLLA_SMOKE_BUILD_STATIC=ON']
        configured = subprocess.run(configure, env=environment, capture_output=True, text=True, timeout=30)
        self.assertEqual(configured.returncode, 0, configured.stdout + configured.stderr)
        result = subprocess.run(['cmake', '--build', str(build), '--verbose'], env=environment,
                                capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        subprocess.run([str(build / 'scylla-cpp-driver-smoke-test-static')], check=True, timeout=15)
        metadata.write_text(header + flags + ' -framework First -framework Second\n')
        configured = subprocess.run(configure, env=environment, capture_output=True, text=True, timeout=30)
        self.assertEqual(configured.returncode, 0, configured.stdout + configured.stderr)
        link = (build / 'CMakeFiles/scylla-cpp-driver-smoke-test-static.dir/link.txt').read_text()
        self.assertIn('-framework First -framework Second', link)
        metadata.write_text(header + flags + ' -framework -lbroken\n')
        result = subprocess.run(configure, env=environment, capture_output=True, text=True, timeout=30)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('Incomplete -framework pair', result.stderr)

    def test_windows_package_failures_stop(self):
        # Exercise the actual Bash -> PowerShell command transport on Linux.
        # Native Windows compiler/installer behavior is deliberately not mocked here.
        for name in ('pwsh', 'pwsh.exe'):
            (self.root / name).symlink_to(PWSH)
        (self.root / 'cpack').write_text('#!/usr/bin/python3\nimport os,sys\nopen(os.environ["SMOKE_LOG"],"a").write("cpack\\n")\nsys.exit(int(os.environ.get("CPACK_FAIL","0")))\n')
        (self.root / 'cpack').chmod(0o755)
        (self.root / 'cmake').write_text('#!/usr/bin/python3\nimport os,sys\nopen(os.environ["SMOKE_LOG"],"a").write("configure\\n" if "-S" in sys.argv else "build\\n")\nsys.exit(int(os.environ.get("CONFIG_FAIL" if "-S" in sys.argv else "BUILD_FAIL","0")))\n')
        (self.root / 'cmake').chmod(0o755)
        build = self.root / 'smoke build'
        build.mkdir()
        command = [shutil.which('make'), '-C', str(Path(__file__).resolve().parents[1] / 'packaging/smoke-test-app'),
                   'build-package', 'OS=Windows_NT', f'BUILD_DIR={build}', 'CPACK_GENERATORS=DEB RPM',
                   'SCYLLA_SMOKE_BUILD_STATIC=ON']
        for failure, expected in [('CONFIG_FAIL', ['configure']), ('BUILD_FAIL', ['configure', 'build']),
                                  ('CPACK_FAIL', ['configure', 'build', 'cpack'])]:
            with self.subTest(failure=failure):
                if self.log.exists():
                    self.log.unlink()
                environment = dict(self.env, **{failure: '37'})
                result = subprocess.run(command, env=environment, capture_output=True, text=True, timeout=30)
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(self.log.read_text().splitlines(), expected)


if __name__ == '__main__':
    unittest.main()
