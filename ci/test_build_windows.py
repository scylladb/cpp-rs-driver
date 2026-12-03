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
        result = subprocess.run([os.environ.get('PWSH', shutil.which('pwsh') or 'pwsh'),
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
        (self.root / 'pwsh').symlink_to(os.environ.get('PWSH', shutil.which('pwsh') or 'pwsh'))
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
        subprocess.run([os.environ.get('PWSH', shutil.which('pwsh') or 'pwsh'),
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


if __name__ == '__main__':
    unittest.main()
