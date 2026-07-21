(ns pgmcp.webui.views.agent-activity
  "Agent activity (ADR-042) — the durable agent↔file↔project view over the
  `agent_file_activity` rollup. For a chosen lookback window, shows which agents
  edited which files in which projects (edit/read counts + recency), rendered as
  sortable widget tables. Reuses the generic data-panel: fetch JSON from
  /api/agent_activity, normalize to sections, render."
  (:require [clojure.string :as str]
            [pgmcp.webui.domain :as domain]
            [pgmcp.webui.views.common :as ui]
            [pgmcp.webui.views.panel :as panel]
            [re-frame.core :as rf]))

(defn agent-activity-url [days]
  (str "/api/agent_activity?days=" (if (str/blank? days) "30" days)))

(defn days-controls [days]
  (into [:span.chips-row]
        (for [d ["7" "30" "90" "365"]]
          [ui/toolbar-button
           {:label (str d "d")
            :active? (= d days)
            :on-click (fn []
                        (rf/dispatch [:ui/set-panel-param :agent-activity :days d])
                        (panel/load! :agent-activity (agent-activity-url d)))}])))

(defn agent-activity-page []
  (let [days @(rf/subscribe [:panel/ui-param :agent-activity :days "30"])]
    [panel/data-panel
     {:id :agent-activity
      :url (agent-activity-url days)
      :normalizer domain/normalized-agent-activity
      :controls [days-controls days]}]))
