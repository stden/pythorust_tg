Feature: Task assistant startup
  The operational bot must reject unsafe configurations before connecting.

  Scenario: No administrators are configured
    When I launch the task assistant without an allowlist
    Then startup rejects "ALLOWED_USERS"

  Scenario Outline: Refuse malformed allowlists
    When I launch the task assistant with allowed users "<users>"
    Then startup rejects "<entry>"

    Examples:
      | users   | entry                 |
      |         | ALLOWED_USERS entry 1 |
      | 123,no  | ALLOWED_USERS entry 2 |
      | 0,123   | ALLOWED_USERS entry 1 |
      | 123,    | ALLOWED_USERS entry 2 |

  Scenario: A valid allowlist reaches token validation
    When I launch the task assistant with allowed users "123, 456"
    Then startup rejects "TASK_ASSISTANT_BOT_TOKEN"
