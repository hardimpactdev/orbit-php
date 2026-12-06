"""The case steps of database:query (swamp/proof/database/query.cases.yaml)."""
import fleet as fleet_module
import registry
from steps import Infra, nodes_of


@registry.step('database_enroll', ('setup',), {'on'}, set(), lock='global')
def database_enroll(run, args):
    """Setup only: the Node's executor enrolled as a database recipient the supported way, a base converge of the Node, as the
    database fixture enrolls app-dev (fleet.database_enroll). Nothing when the Gateway already records one."""
    for node in nodes_of(run, 'database_enroll', args['on']):
        try:
            fleet_module.database_enroll(run.fleet, node)
        except fleet_module.FleetError as error:
            raise Infra(f'database_enroll {node}: {error}') from error
    return []
