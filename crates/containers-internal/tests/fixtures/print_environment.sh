#!/bin/sh
# Stands in for apptainer in
# `native_apptainer_inherits_no_variable_outside_its_environment`: whatever
# its arguments, it prints the environment it runs with. The repository
# carries it so that no test writes a file it then executes.
exec env
