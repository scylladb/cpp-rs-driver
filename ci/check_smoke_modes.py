"""Build installed smoke consumers in all modes.

Usage: python3 ci/check_smoke_modes.py /installed/driver/prefix
Requires installed headers, shared/static libraries and pkg-config metadata.
The executables are launched against a deliberately invalid contact point;
this validates startup and failure propagation without requiring a cluster.
"""
import os
from pathlib import Path
import subprocess
import sys
import tempfile


COMMAND_TIMEOUT = 120


def static_metadata_environment(environment, destination):
    """Hide every shared-driver module while preserving dependency search order."""
    search = environment.get('PKG_CONFIG_PATH', '').split(os.pathsep)
    defaults = environment.get('PKG_CONFIG_LIBDIR')
    if defaults is None:
        defaults = subprocess.check_output(
            ['pkg-config', '--variable=pc_path', 'pkg-config'], env=environment,
            text=True, timeout=15).strip()
    search += defaults.split(os.pathsep)
    destination.mkdir()
    for directory in filter(None, search):
        for metadata in Path(directory).glob('*.pc'):
            target = destination / metadata.name
            if metadata.is_file() and metadata.name != 'scylladb.pc' and not target.exists():
                # Relocatable metadata must retain its original pcfiledir.
                target.write_text(metadata.read_text().replace('${pcfiledir}', str(metadata.parent.resolve())))
    isolated = dict(environment, PKG_CONFIG_PATH=str(destination), PKG_CONFIG_LIBDIR=str(destination))
    absent = subprocess.run(['pkg-config', '--exists', 'scylladb'], env=isolated, timeout=15)
    assert absent.returncode != 0, 'Shared driver metadata leaked into the static-only check'
    return isolated


def main(prefix):
    source = Path(__file__).resolve().parents[1] / 'packaging/smoke-test-app'
    metadata = next(prefix.glob('lib*/**/pkgconfig/scylladb_static.pc')).parent
    search = os.pathsep.join(str(Path(directory).resolve()) for directory in
                             [str(metadata)] + os.environ.get('PKG_CONFIG_PATH', '').split(os.pathsep) if directory)
    environment = dict(os.environ, PKG_CONFIG_PATH=search)
    libdir = subprocess.check_output(['pkg-config', '--variable=libdir', 'scylladb_static'],
                                    env=environment, text=True, timeout=15).strip()
    environment['LD_LIBRARY_PATH'] = os.pathsep.join(filter(None, [libdir, environment.get('LD_LIBRARY_PATH')]))
    with tempfile.TemporaryDirectory(prefix='smoke modes ') as temporary:
        root = Path(temporary)
        for dynamic, static in [(True, False), (False, True), (True, True), (False, False)]:
            label = f'dynamic-{dynamic}-static-{static}'
            build = root / label
            mode_env = environment if dynamic else static_metadata_environment(environment, root / f'{label}-metadata')
            command = ['cmake', '-S', str(source), '-B', str(build),
                       f'-DSCYLLA_SMOKE_BUILD_DYNAMIC={"ON" if dynamic else "OFF"}',
                       f'-DSCYLLA_SMOKE_BUILD_STATIC={"ON" if static else "OFF"}',
                       '-DPKG_CONFIG_USE_CMAKE_PREFIX_PATH=FALSE',
                       f'-DCMAKE_INSTALL_PREFIX={build / "installed"}']
            configured = subprocess.run(command, env=mode_env, capture_output=True, text=True, timeout=COMMAND_TIMEOUT)
            if not dynamic and not static:
                assert configured.returncode != 0 and 'Enable SCYLLA_SMOKE_BUILD_DYNAMIC' in configured.stderr
                print(label, 'rejected correctly', flush=True)
                continue
            assert configured.returncode == 0, configured.stdout + configured.stderr
            subprocess.run(['cmake', '--build', str(build), '--verbose'], env=mode_env, check=True, timeout=COMMAND_TIMEOUT)
            subprocess.run(['cmake', '--install', str(build)], env=mode_env, check=True, timeout=COMMAND_TIMEOUT)
            expected = {'scylla-cpp-driver-smoke-test'} if dynamic else set()
            if static:
                expected.add('scylla-cpp-driver-smoke-test-static')
            installed = build / 'installed/bin'
            assert {p.name for p in installed.iterdir()} == expected
            for name in expected:
                binary = installed / name
                dependencies = subprocess.check_output(['ldd', str(binary)], env=mode_env, text=True, timeout=15)
                assert 'not found' not in dependencies, dependencies
                assert ('libscylladb.so' in dependencies) == (not name.endswith('-static')), dependencies
                run = subprocess.run([str(binary), 'invalid host name'], env=mode_env, capture_output=True, text=True, timeout=20)
                assert run.returncode == 1 and 'Failed to connect to cluster' in run.stderr, run.stdout + run.stderr
            print(label, 'build/install/linkage/startup passed', flush=True)


if __name__ == '__main__':
    main(Path(sys.argv[1]).resolve())
