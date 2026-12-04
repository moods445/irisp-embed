"""Mark the wheel as platform-specific (it bundles a compiled shared library).

The Python code itself is version agnostic (ctypes over a C ABI), so the wheel
gets the `py3-none-<platform>` tag instead of a CPython-specific one.
"""

from setuptools import setup
from setuptools.dist import Distribution


class BinaryDistribution(Distribution):
    def has_ext_modules(self):
        return True


cmdclass = {}

try:  # `wheel` is a build requirement, but keep the build working without it
    from wheel.bdist_wheel import bdist_wheel as _bdist_wheel

    class bdist_wheel(_bdist_wheel):
        def finalize_options(self):
            super().finalize_options()
            self.root_is_pure = False

        def get_tag(self):
            _, _, platform = super().get_tag()
            return "py3", "none", platform

    cmdclass["bdist_wheel"] = bdist_wheel
except ImportError:  # pragma: no cover
    pass


setup(distclass=BinaryDistribution, cmdclass=cmdclass)
